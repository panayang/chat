//! Account-scoped share inventory and revocation.
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShareInfo {
    id: Uuid,
    conversation: Uuid,
    recipient: Option<Uuid>,
    expires: i64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct ShareList {
    items: Vec<ShareInfo>,
    truncated: bool,
}
fn parse_list(value: &Value) -> Result<ShareList, ()> {
    let truncated = value.get("truncated").and_then(Value::as_bool).ok_or(())?;
    let rows = value
        .get("shares")
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 500)
        .ok_or(())?;
    let mut seen = std::collections::BTreeSet::new();
    let parse_id = |v: &Value| Uuid::parse_str(v.as_str().ok_or(())?).map_err(|_| ());
    let items = rows
        .iter()
        .map(|row| {
            let id = parse_id(row.get("id").ok_or(())?)?;
            if !seen.insert(id) {
                return Err(());
            }
            let conversation = parse_id(row.get("conversation_id").ok_or(())?)?;
            let recipient = match row.get("recipient").ok_or(())? {
                Value::Null => None,
                v => Some(parse_id(v)?),
            };
            let expires = row
                .get("expires_unix")
                .and_then(Value::as_i64)
                .filter(|v| *v >= 0)
                .ok_or(())?;
            Ok(ShareInfo {
                id,
                conversation,
                recipient,
                expires,
            })
        })
        .collect::<Result<Vec<_>, ()>>()?;
    Ok(ShareList { items, truncated })
}

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use crate::passkey::{Session, request};
    use leptos::{prelude::*, reactive::owner::LocalStorage};
    use wasm_bindgen_futures::spawn_local;
    #[component]
    pub(crate) fn ServerShares(
        chinese: RwSignal<bool>,
        signed_in: RwSignal<bool>,
        session: StoredValue<Option<Session>, LocalStorage>,
        on_revoke: Callback<Uuid>,
    ) -> impl IntoView {
        let owner = RwSignal::new(None::<Uuid>);
        let list = RwSignal::new(None::<ShareList>);
        let selected = RwSignal::new(None::<Uuid>);
        let busy = RwSignal::new(false);
        let status = RwSignal::new(String::new());
        view! { <section class="panel-card">
            <h3 class="panel-title">{move || if chinese.get() { "管理已创建的分享" } else { "Manage created shares" }}</h3>
            <p class="subtle">{move || if chinese.get() { "列表不包含令牌；撤销会使该分享失效。最多显示 500 条。" } else { "The list does not contain tokens. Revocation invalidates the share. At most 500 entries are shown." }}</p>
            <button disabled=move || !signed_in.get() || busy.get() on:click=move |_| {
                let Some(current) = session.get_value() else { return; }; busy.set(true); owner.set(None); list.set(None); selected.set(None); status.set(String::new());
                spawn_local(async move {
                    let result = async { let response = request("GET", "/api/shares", None, Some(current.token.as_str())).await?.ok_or(())?; parse_list(&response) }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) { match result { Ok(value) => { list.set(Some(value)); owner.set(Some(current.id)); }, Err(()) => status.set("无法获取分享列表 / Unable to load shares".into()) } }
                    busy.set(false);
                });
            }>{move || if chinese.get() { "刷新分享" } else { "Refresh shares" }}</button>
            {move || {
                let active = signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id) == owner.get()));
                if active { list.get().map(|page| view! {
                    {if page.truncated { view! { <p>{if chinese.get() { "列表已截断" } else { "List truncated" }}</p> }.into_any() } else { ().into_any() }}
                    {page.items.into_iter().map(|item| { let id = item.id; view! { <div>
                        <span>{format!("{} · chat {} · recipient {} · expires {}", id, item.conversation, item.recipient.map_or("public".to_owned(), |id| id.to_string()), item.expires)}</span>
                        <button disabled=move || busy.get() on:click=move |_| { selected.set(Some(id)); status.set("请确认要撤销的分享 / Confirm the share to revoke".into()); }>{move || if chinese.get() { "选择" } else { "Select" }}</button>
                    </div> } }).collect_view()}
                }).into_any() } else { ().into_any() }
            }}
            {move || selected.get().filter(|_| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id) == owner.get()))).map(|id| view! { <p>{format!("{} {id}", if chinese.get() { "撤销分享：" } else { "Revoke share:" })}</p> })}
            <button disabled=move || !signed_in.get() || busy.get() || selected.get().is_none() on:click=move |_| {
                let Some(current) = session.get_value() else { return; }; let Some(id) = selected.get_untracked() else { return; };
                if owner.get_untracked() != Some(current.id) || !list.with_untracked(|p| p.as_ref().is_some_and(|p| p.items.iter().any(|v| v.id == id))) { selected.set(None); return; }
                selected.set(None); busy.set(true); status.set(String::new());
                spawn_local(async move {
                    let result = request("DELETE", &format!("/api/shares/{id}"), None, Some(current.token.as_str())).await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) { match result { Ok(None) => { on_revoke.run(id); list.update(|v| { if let Some(page) = v { page.items.retain(|v| v.id != id); } }); status.set("分享已撤销 / Share revoked".into()); }, _ => { owner.set(None); list.set(None); status.set("撤销失败或结果未知，请刷新 / Revocation failed or result unknown; refresh".into()); } } }
                    busy.set(false);
                });
            }>{move || if chinese.get() { "确认撤销分享" } else { "Confirm revocation" }}</button>
            <p role="status">{move || if signed_in.get() { status.get() } else { String::new() }}</p>
        </section> }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::ServerShares;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn validates_share_list_and_privacy_fields() {
        let id = Uuid::new_v4();
        let chat = Uuid::new_v4();
        let item = json!({"id":id,"conversation_id":chat,"recipient":null,"expires_unix":42});
        assert_eq!(
            parse_list(&json!({"shares":[item],"truncated":false}))
                .unwrap()
                .items[0]
                .recipient,
            None
        );
        assert!(parse_list(&json!({"shares":[item,item],"truncated":false})).is_err());
        let mut bad = item.clone();
        bad["recipient"] = json!("invalid");
        assert!(parse_list(&json!({"shares":[bad],"truncated":false})).is_err());
        assert!(parse_list(&json!({"shares":[item]})).is_err());
    }
}
