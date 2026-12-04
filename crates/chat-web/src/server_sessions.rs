//! Read and revoke account sessions without exposing session bearer tokens.
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionInfo {
    id: Uuid,
    label: String,
    created: i64,
    last_seen: i64,
    expires: i64,
}

fn parse_sessions(value: &Value) -> Result<Vec<SessionInfo>, ()> {
    let rows = value
        .get("sessions")
        .and_then(Value::as_array)
        .filter(|rows| rows.len() <= 256)
        .ok_or(())?;
    let mut ids = BTreeSet::new();
    rows.iter()
        .map(|row| {
            let id = Uuid::parse_str(row.get("id").and_then(Value::as_str).ok_or(())?)
                .map_err(|_| ())?;
            if !ids.insert(id) {
                return Err(());
            }
            let label = row
                .get("device_label")
                .and_then(Value::as_str)
                .filter(|v| {
                    !v.trim().is_empty() && v.len() <= 100 && !v.chars().any(char::is_control)
                })
                .ok_or(())?
                .to_owned();
            let time = |key| {
                row.get(key)
                    .and_then(Value::as_i64)
                    .filter(|v| *v >= 0)
                    .ok_or(())
            };
            let created = time("created_unix")?;
            let last_seen = time("last_seen_unix")?;
            let expires = time("expires_unix")?;
            Ok(SessionInfo {
                id,
                label,
                created,
                last_seen,
                expires,
            })
        })
        .collect()
}

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use crate::passkey::{Session, parse_session, request};
    use leptos::{prelude::*, reactive::owner::LocalStorage};
    use wasm_bindgen_futures::spawn_local;

    #[component]
    pub(crate) fn ServerSessions(
        chinese: RwSignal<bool>,
        signed_in: RwSignal<bool>,
        session: StoredValue<Option<Session>, LocalStorage>,
    ) -> impl IntoView {
        let busy = RwSignal::new(false);
        let owner = RwSignal::new(None::<Uuid>);
        let account = RwSignal::new(None::<(Uuid, Uuid)>);
        let sessions = RwSignal::new(Vec::<SessionInfo>::new());
        let selected = RwSignal::new(None::<Uuid>);
        let message = RwSignal::new(String::new());
        view! {
            <section class="panel-card">
                <h3 class="panel-title">{move || if chinese.get() { "登录会话管理" } else { "Manage sign-in sessions" }}</h3>
                <p class="subtle">{move || if chinese.get() { "仅列出当前账户未撤销且未过期的活跃会话；可轮换当前会话令牌。时间为 Unix 秒。" } else { "Lists active, unexpired sessions on this account; supports rotating the current session token. Times are Unix seconds." }}</p>
                <div class="btn-row">
                <button type="button" class="btn-secondary" disabled=move || !signed_in.get() || busy.get() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    busy.set(true); message.set(String::new());
                    spawn_local(async move {
                        let result = async {
                            let response = request("POST", "/api/sessions/rotate", None, Some(current.token.as_str())).await?.ok_or(())?;
                            parse_session(&response)
                        }.await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) {
                            match result {
                                Ok(rotated) => {
                                    session.set_value(Some(rotated));
                                    owner.set(None);
                                    sessions.set(Vec::new());
                                    selected.set(None);
                                    message.set(if chinese.get_untracked() { "会话令牌已轮换" } else { "Session token rotated" }.into());
                                }
                                Err(()) => message.set(if chinese.get_untracked() { "会话轮换失败" } else { "Session rotation failed" }.into()),
                            }
                        }
                        busy.set(false);
                    });
                }>{move || if chinese.get() { "轮换当前会话" } else { "Rotate session" }}</button>
                <button type="button" class="btn-secondary" disabled=move || !signed_in.get() || busy.get() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    busy.set(true); account.set(None); message.set(String::new());
                    spawn_local(async move {
                        let result = async { let response = request("GET", "/api/account", None, Some(current.token.as_str())).await?.ok_or(())?;
                            Uuid::parse_str(response.get("user_id").and_then(Value::as_str).ok_or(())?).map_err(|_| ()) }.await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) {
                            match result { Ok(id) => account.set(Some((current.id,id))), Err(()) => message.set("无法获取账户 ID / Unable to load account ID".into()) }
                        }
                        busy.set(false);
                    });
                }>{move || if chinese.get() { "显示我的账户 ID" } else { "Show my account ID" }}</button>
                </div>
                {move || account.get().filter(|(owner,_)| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| s.id == *owner))).map(|(_,id)| view! { <p>{format!("{} {id}", if chinese.get() { "账户 ID：" } else { "Account ID:" })}</p> })}
                <button disabled=move || !signed_in.get() || busy.get() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    busy.set(true); owner.set(None); sessions.set(Vec::new()); selected.set(None); message.set(String::new());
                    spawn_local(async move {
                        let result = async { let response = request("GET", "/api/sessions", None, Some(current.token.as_str())).await?.ok_or(())?; parse_sessions(&response) }.await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) {
                            match result { Ok(value) => { sessions.set(value); owner.set(Some(current.id)); }, Err(()) => message.set("无法获取会话列表 / Unable to load sessions".into()) }
                        }
                        busy.set(false);
                    });
                }>{move || if chinese.get() { "刷新会话" } else { "Refresh sessions" }}</button>
                {move || {
                    let active = signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id) == owner.get()));
                    if active { sessions.get().into_iter().map(|entry| {
                        let id = entry.id;
                        let is_current = Some(id) == owner.get_untracked();
                        view! { <div>
                            <span>{if chinese.get() { format!("{} · {} · 创建 {} · 最近活动 {} · 过期 {}", entry.label, id, entry.created, entry.last_seen, entry.expires) } else { format!("{} · {} · created {} · last {} · expires {}", entry.label, id, entry.created, entry.last_seen, entry.expires) }}</span>
                            <button disabled=move || busy.get() || is_current on:click=move |_| { selected.set(Some(id)); message.set("请确认要撤销的会话 / Confirm the session to revoke".into()); }>{move || if is_current { if chinese.get() { "当前" } else { "Current" } } else if chinese.get() { "选择" } else { "Select" }}</button>
                        </div> }
                    }).collect_view().into_any() } else { ().into_any() }
                }}
                {move || selected.get().filter(|_| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id) == owner.get()))).map(|id| view! { <p>{if chinese.get() { format!("撤销会话：{id}") } else { format!("Revoke session: {id}") }}</p> })}
                <button disabled=move || !signed_in.get() || busy.get() || selected.get().is_none() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    let Some(target) = selected.get_untracked() else { return; };
                    if owner.get_untracked() != Some(current.id) || target == current.id || !sessions.with_untracked(|s| s.iter().any(|entry| entry.id == target)) { selected.set(None); return; }
                    selected.set(None); busy.set(true); message.set(String::new());
                    spawn_local(async move {
                        let result = request("DELETE", &format!("/api/sessions/{target}"), None, Some(current.token.as_str())).await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) {
                            match result { Ok(None) => { sessions.update(|s| s.retain(|entry| entry.id != target)); message.set("会话已撤销 / Session revoked".into()); }, _ => { owner.set(None); sessions.set(Vec::new()); message.set("撤销失败或结果未知，请刷新 / Revocation failed or result unknown; refresh".into()); } }
                        }
                        busy.set(false);
                    });
                }>{move || if chinese.get() { "确认撤销所选会话" } else { "Confirm session revocation" }}</button>
                <p role="status">{move || if signed_in.get() { message.get() } else { String::new() }}</p>
            </section>
        }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::ServerSessions;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn validates_session_entries_and_rejects_duplicate_ids() {
        let id = Uuid::new_v4();
        let item = json!({"id":id,"device_label":"Browser", "created_unix":10,"last_seen_unix":11,"expires_unix":20});
        assert_eq!(
            parse_sessions(&json!({"sessions":[item]})).unwrap()[0].id,
            id
        );
        assert!(parse_sessions(&json!({"sessions":[item,item]})).is_err());
        for (key, value) in [
            ("id", json!("bad")),
            ("device_label", json!("bad\nlabel")),
            ("created_unix", json!(-1)),
            ("expires_unix", Value::Null),
        ] {
            let mut bad = item.clone();
            bad[key] = value;
            assert!(parse_sessions(&json!({"sessions":[bad]})).is_err());
        }
        assert!(parse_sessions(&json!({"sessions":vec![item;257]})).is_err());
    }
}
