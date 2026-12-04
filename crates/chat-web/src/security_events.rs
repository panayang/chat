//! Validated, account-scoped security event pagination.
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Event {
    id: i64,
    kind: String,
    created: i64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct EventPage {
    events: Vec<Event>,
    next: Option<i64>,
}
fn parse_events(value: &Value, before: Option<i64>) -> Result<EventPage, ()> {
    if before.is_some_and(|v| v <= 0) {
        return Err(());
    }
    let rows = value
        .get("events")
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 50)
        .ok_or(())?;
    let mut previous = before;
    let events = rows
        .iter()
        .map(|row| {
            let id = row
                .get("id")
                .and_then(Value::as_i64)
                .filter(|v| *v > 0)
                .ok_or(())?;
            if previous.is_some_and(|v| id >= v) {
                return Err(());
            }
            previous = Some(id);
            let kind = row
                .get("kind")
                .and_then(Value::as_str)
                .filter(|v| {
                    matches!(
                        *v,
                        "passkey_added"
                            | "passkey_revoked"
                            | "passkey_restored"
                            | "piv_added"
                            | "piv_revoked"
                            | "piv_restored"
                            | "session_started"
                            | "session_revoked"
                            | "session_restored"
                            | "totp_activated"
                            | "account_disabled"
                            | "account_reenabled"
                    )
                })
                .ok_or(())?
                .to_owned();
            let created = row
                .get("created_unix")
                .and_then(Value::as_i64)
                .filter(|v| *v >= 0)
                .ok_or(())?;
            Ok(Event { id, kind, created })
        })
        .collect::<Result<Vec<_>, ()>>()?;
    let next = match value.get("next_before").ok_or(())? {
        Value::Null => None,
        Value::Number(v) => Some(v.as_i64().filter(|v| *v > 0).ok_or(())?),
        _ => return Err(()),
    };
    if next.is_some_and(|v| events.len() != 50 || events.last().is_none_or(|e| e.id != v)) {
        return Err(());
    }
    Ok(EventPage { events, next })
}

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use crate::passkey::{Session, request};
    use leptos::{prelude::*, reactive::owner::LocalStorage};
    use uuid::Uuid;
    use wasm_bindgen_futures::spawn_local;
    fn name(kind: &str, chinese: bool) -> &str {
        match (kind, chinese) {
            ("passkey_added", true) => "添加 Passkey",
            ("passkey_revoked", true) => "撤销 Passkey",
            ("passkey_restored", true) => "恢复 Passkey",
            ("piv_added", true) => "添加 PIV 证书",
            ("piv_revoked", true) => "撤销 PIV 证书",
            ("piv_restored", true) => "恢复 PIV 证书",
            ("session_started", true) => "创建会话",
            ("session_revoked", true) => "撤销会话",
            ("session_restored", true) => "恢复会话",
            ("totp_activated", true) => "启用 TOTP",
            ("account_disabled", true) => "停用账户",
            ("account_reenabled", true) => "重新启用账户",
            ("piv_added", false) => "PIV certificate added",
            ("piv_revoked", false) => "PIV certificate revoked",
            ("piv_restored", false) => "PIV certificate restored",
            _ => kind,
        }
    }
    #[component]
    pub(crate) fn SecurityEvents(
        chinese: RwSignal<bool>,
        signed_in: RwSignal<bool>,
        session: StoredValue<Option<Session>, LocalStorage>,
    ) -> impl IntoView {
        let owner = RwSignal::new(None::<Uuid>);
        let page = RwSignal::new(None::<EventPage>);
        let busy = RwSignal::new(false);
        let status = RwSignal::new(String::new());
        Effect::new(move |_| {
            if !signed_in.get() {
                owner.set(None);
                page.set(None);
                status.set(String::new());
            }
        });
        view! { <section id="security-events" class="panel-card">
            <h3 class="panel-title">{move || if chinese.get() { "账户安全事件" } else { "Account security events" }}</h3>
            <p class="subtle">{move || if chinese.get() { "仅显示服务端记录的部分账户事件，按事件 ID 倒序；这不是完整安全审计。时间为 Unix 秒。" } else { "Shows only selected server-recorded account events, newest event ID first; this is not a complete security audit. Times are Unix seconds." }}</p>
            <button disabled=move || !signed_in.get() || busy.get() on:click=move |_| {
                let Some(current)=session.get_value() else { return; }; busy.set(true); owner.set(None); page.set(None); status.set(String::new());
                spawn_local(async move { let result=async { let v=request("GET","/api/security-events",None,Some(current.token.as_str())).await?.ok_or(())?; parse_events(&v,None) }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) { match result { Ok(v)=>{ page.set(Some(v)); owner.set(Some(current.id)); }, Err(())=>status.set("无法获取安全事件 / Unable to load security events".into()) } } busy.set(false); });
            }>{move || if chinese.get() { "刷新安全事件" } else { "Refresh security events" }}</button>
            <button disabled=move || !signed_in.get() || busy.get() || page.get().as_ref().is_none_or(|v| v.next.is_none()) || !session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id)==owner.get())) on:click=move |_| {
                let Some(current)=session.get_value() else { return; }; if owner.get_untracked()!=Some(current.id) { return; }
                let Some(before)=page.get_untracked().and_then(|v| v.next) else { return; }; busy.set(true); status.set(String::new());
                spawn_local(async move { let result=async { let path=format!("/api/security-events?before={before}"); let v=request("GET",&path,None,Some(current.token.as_str())).await?.ok_or(())?; parse_events(&v,Some(before)) }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) && owner.get_untracked()==Some(current.id) { match result { Ok(v)=>page.set(Some(v)), Err(())=>status.set("无法获取下一页 / Unable to load next page".into()) } } busy.set(false); });
            }>{move || if chinese.get() { "更早的事件" } else { "Older events" }}</button>
            {move || { let active=signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id)==owner.get())); if active { page.get().map(|p| {
                if p.events.is_empty() { view! { <p>{if chinese.get() { "此页无事件" } else { "No events on this page" }}</p> }.into_any() }
                else { p.events.into_iter().map(|event| view! { <p>{format!("{} · {} · {}",event.id,name(&event.kind,chinese.get()),event.created)}</p> }).collect_view().into_any() }
            }).into_any() } else { ().into_any() } }}
            <p role="status">{move || if signed_in.get() { status.get() } else { String::new() }}</p>
        </section> }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::SecurityEvents;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn checks_event_order_types_and_cursor() {
        let event = |id| json!({"id":id,"kind":"session_started","created_unix":10});
        assert_eq!(
            parse_events(
                &json!({"events":[event(3),event(2)],"next_before":null}),
                None
            )
            .unwrap()
            .events
            .len(),
            2
        );
        assert!(
            parse_events(
                &json!({"events":[event(2),event(3)],"next_before":null}),
                None
            )
            .is_err()
        );
        assert!(parse_events(&json!({"events":[event(3)],"next_before":3}), None).is_err());
        assert!(parse_events(&json!({"events":[event(3)],"next_before":null}), Some(3)).is_err());
        let mut piv = event(1);
        piv["kind"] = json!("piv_added");
        assert!(parse_events(&json!({"events":[event(3),event(2),piv],"next_before":null}), None).is_ok());
        let mut bad = event(2);
        bad["kind"] = json!("other");
        assert!(parse_events(&json!({"events":[bad],"next_before":null}), None).is_err());
        let rows = (1..=50).rev().map(event).collect::<Vec<_>>();
        assert_eq!(
            parse_events(&json!({"events":rows,"next_before":1}), None)
                .unwrap()
                .next,
            Some(1)
        );
    }
}
