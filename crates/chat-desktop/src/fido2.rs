//! Pure-Rust FIDO2 / CTAP2 authenticator transport (Linux `/dev/hidraw*`, no C headers).
#![cfg(any(target_os = "linux", target_os = "windows"))]

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[cfg(target_os = "linux")]
mod linux_hid {
    use super::*;
    use ciborium::Value as Cbor;
    use std::{
        fs::{self, OpenOptions},
        io::{Read, Write},
        os::unix::fs::OpenOptionsExt,
        path::PathBuf,
        time::{Duration, Instant},
    };

    const FIDO_USAGE_PAGE: &[u8] = &[0x06, 0xd0, 0xf1];
    const CMD_INIT: u8 = 0x86;
    const CMD_CBOR: u8 = 0x90;
    const CMD_KEEPALIVE: u8 = 0xbb;
    const CMD_ERROR: u8 = 0xbf;

    fn find_fido_hidraw() -> Result<Vec<PathBuf>, String> {
        let entries = fs::read_dir("/sys/class/hidraw")
            .map_err(|_| "Cannot access /sys/class/hidraw".to_owned())?;
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let desc_path = entry.path().join("device/report_descriptor");
            if let Ok(desc) = fs::read(&desc_path)
                && desc.windows(FIDO_USAGE_PAGE.len()).any(|w| w == FIDO_USAGE_PAGE)
            {
                out.push(PathBuf::from("/dev").join(name));
            }
        }
        if out.is_empty() {
            return Err("未检测到 FIDO2 USB 安全密钥 / No FIDO2 USB security key found in /dev/hidraw*".into());
        }
        Ok(out)
    }

    fn exchange_cbor(path: &PathBuf, cbor_payload: &[u8]) -> Result<Vec<u8>, String> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("无法打开安全密钥 {path:?}: {e}"))?;

        let nonce = [0x41u8, 0x50, 0x49, 0x43, 0x48, 0x41, 0x54, 0x31];
        send_hid(&mut file, [0xff; 4], CMD_INIT, &nonce)?;
        let (cmd, init_resp) = recv_hid(&mut file, [0xff; 4], Duration::from_secs(3))?;
        if cmd != CMD_INIT || init_resp.len() < 12 || init_resp[..8] != nonce {
            return Err("CTAPHID INIT failed".into());
        }
        let cid: [u8; 4] = init_resp[8..12].try_into().map_err(|_| "bad cid")?;
        send_hid(&mut file, cid, CMD_CBOR, cbor_payload)?;
        let (cmd, resp) = recv_hid(&mut file, cid, Duration::from_secs(25))?;
        if cmd != CMD_CBOR || resp.is_empty() {
            return Err("CTAP2 response error".into());
        }
        Ok(resp)
    }

    fn send_hid(file: &mut fs::File, cid: [u8; 4], cmd: u8, payload: &[u8]) -> Result<(), String> {
        let mut pkt = [0u8; 65];
        pkt[1..5].copy_from_slice(&cid);
        pkt[5] = cmd | 0x80;
        let len = u16::try_from(payload.len()).map_err(|_| "payload too large")?;
        pkt[6..8].copy_from_slice(&len.to_be_bytes());
        let first = payload.len().min(57);
        pkt[8..8 + first].copy_from_slice(&payload[..first]);
        write_all_nb(file, &pkt)?;
        let mut offset = first;
        let mut seq = 0u8;
        while offset < payload.len() {
            pkt = [0u8; 65];
            pkt[1..5].copy_from_slice(&cid);
            pkt[5] = seq;
            let chunk = (payload.len() - offset).min(59);
            pkt[6..6 + chunk].copy_from_slice(&payload[offset..offset + chunk]);
            write_all_nb(file, &pkt)?;
            offset += chunk;
            seq = seq.checked_add(1).ok_or("too many HID packets")?;
        }
        Ok(())
    }

    fn write_all_nb(file: &mut fs::File, data: &[u8]) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut off = 0;
        while off < data.len() {
            match file.write(&data[off..]) {
                Ok(n) if n > 0 => off += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(_) | Err(_) => return Err("HID write failed".into()),
            }
        }
        Ok(())
    }

    fn read_pkt(file: &mut fs::File, deadline: Instant) -> Result<[u8; 64], String> {
        let mut buf = [0u8; 64];
        loop {
            match file.read(&mut buf) {
                Ok(64) => return Ok(buf),
                Ok(_) => return Err("short HID packet".into()),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err("安全密钥操作超时（请轻触密钥）/ Security key timed out (touch device)".into());
                    }
                    std::thread::sleep(Duration::from_millis(12));
                }
                Err(e) => return Err(format!("HID read error: {e}")),
            }
        }
    }

    fn recv_hid(file: &mut fs::File, expected_cid: [u8; 4], timeout: Duration) -> Result<(u8, Vec<u8>), String> {
        let deadline = Instant::now() + timeout;
        loop {
            let pkt = read_pkt(file, deadline)?;
            if pkt[0..4] != expected_cid {
                continue;
            }
            let cmd = pkt[4];
            if cmd == CMD_KEEPALIVE {
                continue;
            }
            if cmd == CMD_ERROR {
                let code = pkt.get(7).copied().unwrap_or(0);
                return Err(format!("CTAPHID error 0x{code:02x}"));
            }
            let total = usize::from(u16::from_be_bytes([pkt[5], pkt[6]]));
            let mut out = Vec::with_capacity(total);
            let first = total.min(57);
            out.extend_from_slice(&pkt[7..7 + first]);
            let mut seq = 0u8;
            while out.len() < total {
                let cont = read_pkt(file, deadline)?;
                if cont[0..4] != expected_cid || cont[4] != seq {
                    continue;
                }
                let take = (total - out.len()).min(59);
                out.extend_from_slice(&cont[5..5 + take]);
                seq = seq.wrapping_add(1);
            }
            return Ok((cmd, out));
        }
    }

    fn cbor_bytes(value: &Cbor) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        ciborium::into_writer(value, &mut out).map_err(|_| "CBOR encode error".to_owned())?;
        Ok(out)
    }

    fn map_get<'a>(map: &'a [(Cbor, Cbor)], key: i64) -> Option<&'a Cbor> {
        map.iter().find_map(|(k, v)| match k {
            Cbor::Integer(i) if i128::from(*i) == i128::from(key) => Some(v),
            _ => None,
        })
    }

    fn extract_pk<'a>(options: &'a Value) -> &'a Value {
        options.get("publicKey").unwrap_or(options)
    }

    fn make_client_data(typ: &str, challenge: &str, origin: &str) -> Result<(String, [u8; 32]), String> {
        let json_str = serde_json::to_string(&json!({
            "type": typ,
            "challenge": challenge,
            "origin": origin,
            "crossOrigin": false,
        }))
        .map_err(|_| "clientDataJSON error")?;
        let hash: [u8; 32] = Sha256::digest(json_str.as_bytes()).into();
        Ok((URL_SAFE_NO_PAD.encode(json_str.as_bytes()), hash))
    }

    fn decode_desc_list(arr: Option<&Vec<Value>>) -> Vec<Cbor> {
        arr.into_iter()
            .flatten()
            .filter_map(|item| {
                let id_b64 = item.get("id")?.as_str()?;
                let id = URL_SAFE_NO_PAD.decode(id_b64).ok()?;
                Some(Cbor::Map(vec![
                    (Cbor::Text("type".into()), Cbor::Text("public-key".into())),
                    (Cbor::Text("id".into()), Cbor::Bytes(id)),
                ]))
            })
            .collect()
    }

    fn parse_auth_data_cred_id(auth_data: &[u8]) -> Result<Vec<u8>, String> {
        // rpIdHash(32) + flags(1) + signCount(4) = 37; AT flag is bit 6 (0x40).
        if auth_data.len() < 55 || (auth_data[32] & 0x40) == 0 {
            return Err("Missing attested credential data".into());
        }
        let len = usize::from(u16::from_be_bytes([auth_data[53], auth_data[54]]));
        if auth_data.len() < 55 + len {
            return Err("Truncated credential ID".into());
        }
        Ok(auth_data[55..55 + len].to_vec())
    }

    pub(crate) fn create_credential(options: &Value, origin: &str) -> Result<Value, String> {
        let pk = extract_pk(options);
        let challenge = pk["challenge"].as_str().ok_or("Missing challenge")?;
        let rp_id = pk["rp"]["id"].as_str().ok_or("Missing rp.id")?;
        let rp_name = pk["rp"]["name"].as_str().unwrap_or(rp_id);
        let user_id = URL_SAFE_NO_PAD
            .decode(pk["user"]["id"].as_str().ok_or("Missing user.id")?)
            .map_err(|_| "Invalid user.id")?;
        let user_name = pk["user"]["name"].as_str().unwrap_or("user");
        let (client_data_b64, client_hash) = make_client_data("webauthn.create", challenge, origin)?;

        let mut req_map = vec![
            (Cbor::Integer(1.into()), Cbor::Bytes(client_hash.to_vec())),
            (Cbor::Integer(2.into()), Cbor::Map(vec![
                (Cbor::Text("id".into()), Cbor::Text(rp_id.into())),
                (Cbor::Text("name".into()), Cbor::Text(rp_name.into())),
            ])),
            (Cbor::Integer(3.into()), Cbor::Map(vec![
                (Cbor::Text("id".into()), Cbor::Bytes(user_id)),
                (Cbor::Text("name".into()), Cbor::Text(user_name.into())),
            ])),
            (Cbor::Integer(4.into()), Cbor::Array(vec![
                Cbor::Map(vec![
                    (Cbor::Text("type".into()), Cbor::Text("public-key".into())),
                    (Cbor::Text("alg".into()), Cbor::Integer((-7).into())),
                ]),
                Cbor::Map(vec![
                    (Cbor::Text("type".into()), Cbor::Text("public-key".into())),
                    (Cbor::Text("alg".into()), Cbor::Integer((-257).into())),
                ]),
            ])),
        ];
        let excl = decode_desc_list(pk.get("excludeCredentials").and_then(Value::as_array));
        if !excl.is_empty() {
            req_map.push((Cbor::Integer(5.into()), Cbor::Array(excl)));
        }

        let mut payload = vec![0x01u8]; // authenticatorMakeCredential
        payload.extend_from_slice(&cbor_bytes(&Cbor::Map(req_map))?);

        let devices = find_fido_hidraw()?;
        let mut last_err = String::new();
        for path in devices {
            match exchange_cbor(&path, &payload) {
                Ok(resp) => {
                    if resp[0] != 0 {
                        last_err = format!("CTAP2 makeCredential status 0x{:02x}", resp[0]);
                        continue;
                    }
                    let decoded: Cbor = ciborium::from_reader(&resp[1..]).map_err(|_| "Bad CTAP2 CBOR")?;
                    let Cbor::Map(map) = decoded else { return Err("Expected CBOR map".into()) };
                    let fmt = map_get(&map, 1).cloned().ok_or("Missing fmt")?;
                    let auth_cbor = map_get(&map, 2).cloned().ok_or("Missing authData")?;
                    let att_stmt = map_get(&map, 3).cloned().ok_or("Missing attStmt")?;
                    let Cbor::Bytes(ref auth_bytes) = auth_cbor else { return Err("Bad authData".into()) };
                    let cred_id = parse_auth_data_cred_id(auth_bytes)?;
                    let att_obj = cbor_bytes(&Cbor::Map(vec![
                        (Cbor::Text("fmt".into()), fmt),
                        (Cbor::Text("authData".into()), auth_cbor),
                        (Cbor::Text("attStmt".into()), att_stmt),
                    ]))?;
                    let id_b64 = URL_SAFE_NO_PAD.encode(cred_id);
                    return Ok(json!({
                        "id": id_b64,
                        "rawId": id_b64,
                        "type": "public-key",
                        "response": {
                            "clientDataJSON": client_data_b64,
                            "attestationObject": URL_SAFE_NO_PAD.encode(att_obj),
                        },
                        "clientExtensionResults": {},
                    }));
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    pub(crate) fn get_assertion(options: &Value, origin: &str) -> Result<Value, String> {
        let pk = extract_pk(options);
        let challenge = pk["challenge"].as_str().ok_or("Missing challenge")?;
        let rp_id = pk["rpId"].as_str().ok_or("Missing rpId")?;
        let (client_data_b64, client_hash) = make_client_data("webauthn.get", challenge, origin)?;

        let mut req_map = vec![
            (Cbor::Integer(1.into()), Cbor::Text(rp_id.into())),
            (Cbor::Integer(2.into()), Cbor::Bytes(client_hash.to_vec())),
        ];
        let allow = decode_desc_list(pk.get("allowCredentials").and_then(Value::as_array));
        if !allow.is_empty() {
            req_map.push((Cbor::Integer(3.into()), Cbor::Array(allow)));
        }

        let mut payload = vec![0x02u8]; // authenticatorGetAssertion
        payload.extend_from_slice(&cbor_bytes(&Cbor::Map(req_map))?);

        let devices = find_fido_hidraw()?;
        let mut last_err = String::new();
        for path in devices {
            match exchange_cbor(&path, &payload) {
                Ok(resp) => {
                    if resp[0] != 0 {
                        last_err = format!("CTAP2 getAssertion status 0x{:02x}", resp[0]);
                        continue;
                    }
                    let decoded: Cbor = ciborium::from_reader(&resp[1..]).map_err(|_| "Bad CTAP2 CBOR")?;
                    let Cbor::Map(map) = decoded else { return Err("Expected CBOR map".into()) };
                    let cred_id = match map_get(&map, 1) {
                        Some(Cbor::Map(m)) => m.iter().find_map(|(k, v)| match (k, v) {
                            (Cbor::Text(s), Cbor::Bytes(b)) if s == "id" => Some(b.clone()),
                            _ => None,
                        }).ok_or("Missing cred id")?,
                        _ => return Err("Missing credential".into()),
                    };
                    let Some(Cbor::Bytes(auth_bytes)) = map_get(&map, 2) else { return Err("Missing authData".into()) };
                    let Some(Cbor::Bytes(sig)) = map_get(&map, 3) else { return Err("Missing signature".into()) };
                    let user_handle = match map_get(&map, 4) {
                        Some(Cbor::Map(m)) => m.iter().find_map(|(k, v)| match (k, v) {
                            (Cbor::Text(s), Cbor::Bytes(b)) if s == "id" => Some(URL_SAFE_NO_PAD.encode(b)),
                            _ => None,
                        }),
                        _ => None,
                    };
                    let id_b64 = URL_SAFE_NO_PAD.encode(cred_id);
                    return Ok(json!({
                        "id": id_b64,
                        "rawId": id_b64,
                        "type": "public-key",
                        "response": {
                            "clientDataJSON": client_data_b64,
                            "authenticatorData": URL_SAFE_NO_PAD.encode(auth_bytes),
                            "signature": URL_SAFE_NO_PAD.encode(sig),
                            "userHandle": user_handle,
                        },
                        "clientExtensionResults": {},
                    }));
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }
}

#[cfg(target_os = "windows")]
mod win_hid {
    use serde_json::Value;
    pub(crate) fn create_credential(_options: &Value, _origin: &str) -> Result<Value, String> {
        Err("Windows FIDO2 platform bridge requires Win10 WebAuthN prompt; use TOTP or Web client for passkey enrollment".into())
    }
    pub(crate) fn get_assertion(_options: &Value, _origin: &str) -> Result<Value, String> {
        Err("Windows FIDO2 platform bridge requires Win10 WebAuthN prompt; use TOTP or Web client for passkey sign-in".into())
    }
}

pub(crate) fn create_credential(options: &Value, origin: &str) -> Result<Value, String> {
    let _ = (&URL_SAFE_NO_PAD, Sha256::new(), options.get("challenge"));
    #[cfg(target_os = "linux")]
    {
        linux_hid::create_credential(options, origin)
    }
    #[cfg(target_os = "windows")]
    {
        win_hid::create_credential(options, origin)
    }
}

pub(crate) fn get_assertion(options: &Value, origin: &str) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        linux_hid::get_assertion(options, origin)
    }
    #[cfg(target_os = "windows")]
    {
        win_hid::get_assertion(options, origin)
    }
}
