//! Validated, authenticated server model quotations.
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Quote {
    pub(crate) usage: String,
    pub(crate) name: String,
    pub(crate) model_id: String,
    pub(crate) quote_id: Uuid,
    pub(crate) reservation_microusd: i64,
    pub(crate) accepts_images: bool,
}

pub(crate) fn parse_quotes(value: &Value) -> Result<Vec<Quote>, ()> {
    let items = value
        .get("usages")
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 64)
        .ok_or(())?;
    let mut seen = BTreeSet::new();
    items
        .iter()
        .map(|item| {
            let usage = item
                .get("usage")
                .and_then(Value::as_str)
                .filter(|v| {
                    !v.is_empty()
                        && v.len() <= 64
                        && v.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                })
                .ok_or(())?;
            if !seen.insert(usage.to_owned())
                || item.get("capability").and_then(Value::as_str) != Some("chat")
                || !matches!(
                    item.get("settlement").and_then(Value::as_str),
                    Some("auto" | "manual")
                )
            {
                return Err(());
            }
            let safe_text = |key| {
                item.get(key)
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty() && v.len() <= 512 && !v.chars().any(char::is_control))
                    .map(str::to_owned)
                    .ok_or(())
            };
            let name = safe_text("name")?;
            let model_id = safe_text("model_id")?;
            let quote_id = Uuid::parse_str(item.get("quote_id").and_then(Value::as_str).ok_or(())?)
                .map_err(|_| ())?;
            let reservation_microusd = item
                .get("reservation_microusd")
                .and_then(Value::as_i64)
                .filter(|v| *v > 0)
                .ok_or(())?;
            Ok(Quote {
                usage: usage.to_owned(),
                name,
                model_id,
                quote_id,
                reservation_microusd,
                accepts_images: match item.get("accepts_images") {
                    None => false,
                    Some(Value::Bool(v)) => *v,
                    _ => return Err(()),
                },
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Balance {
    pub(crate) limit: i64,
    pub(crate) spent: i64,
    pub(crate) reserved: i64,
}

pub(crate) fn parse_balance(value: &Value) -> Result<Balance, ()> {
    let amount = |key| {
        value
            .get(key)
            .and_then(Value::as_i64)
            .filter(|v| *v >= 0)
            .ok_or(())
    };
    Ok(Balance {
        limit: amount("limit_microusd")?,
        spent: amount("spent_microusd")?,
        reserved: amount("reserved_microusd")?,
    })
}

pub(crate) fn parse_budget(value: &Value) -> Result<(Balance, Balance), ()> {
    Ok((
        parse_balance(value.get("service").ok_or(())?)?,
        parse_balance(value.get("user").ok_or(())?)?,
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingReservation {
    request: Uuid,
    conversation: Option<Uuid>,
    leaf: Option<Uuid>,
    state: String,
    reserved: i64,
    created_unix: i64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingPage {
    items: Vec<PendingReservation>,
    next: Option<Uuid>,
}
fn optional_uuid(value: &Value) -> Result<Option<Uuid>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Uuid::parse_str(s).map(Some).map_err(|_| ()),
        _ => Err(()),
    }
}
fn parse_pending_page(value: &Value, after: Option<Uuid>) -> Result<PendingPage, ()> {
    let next = optional_uuid(value.get("next").ok_or(())?)?;
    let items = value
        .get("items")
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 100)
        .ok_or(())?;
    let mut previous = after;
    let items = items
        .iter()
        .map(|item| {
            let request = optional_uuid(item.get("request_id").ok_or(())?)?.ok_or(())?;
            if previous.is_some_and(|id| request <= id) {
                return Err(());
            }
            previous = Some(request);
            let conversation = optional_uuid(item.get("conversation_id").ok_or(())?)?;
            let leaf = optional_uuid(item.get("leaf_id").ok_or(())?)?;
            let state = item
                .get("state")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "reserved" | "in_flight"))
                .ok_or(())?
                .to_owned();
            let reserved = item
                .get("reserved_microusd")
                .and_then(Value::as_i64)
                .filter(|n| *n > 0)
                .ok_or(())?;
            let created_unix = item
                .get("created_unix")
                .and_then(Value::as_i64)
                .filter(|n| *n >= 0)
                .ok_or(())?;
            Ok(PendingReservation {
                request,
                conversation,
                leaf,
                state,
                reserved,
                created_unix,
            })
        })
        .collect::<Result<Vec<_>, ()>>()?;
    if next.is_some_and(|id| items.last().is_none_or(|item| item.request != id)) {
        return Err(());
    }
    Ok(PendingPage { items, next })
}

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use crate::passkey::{Session, request};
    use leptos::{prelude::*, reactive::owner::LocalStorage};
    use wasm_bindgen_futures::spawn_local;

    #[component]
    pub(crate) fn ServerModels(
        chinese: RwSignal<bool>,
        signed_in: RwSignal<bool>,
        session: StoredValue<Option<Session>, LocalStorage>,
    ) -> impl IntoView {
        let pending = RwSignal::new(false);
        let owner = RwSignal::new(None::<Uuid>);
        let quotes = RwSignal::new(Vec::<Quote>::new());
        let message = RwSignal::new(String::new());
        let budget = RwSignal::new(None::<(Balance, Balance)>);
        let budget_owner = RwSignal::new(None::<Uuid>);
        let pending_page = RwSignal::new(None::<PendingPage>);
        let page_owner = RwSignal::new(None::<Uuid>);
        view! {
            <section class="panel-card">
                <h3 class="panel-title">{move || if chinese.get() { "服务器模型与额度" } else { "Server models and budgets" }}</h3>
                <p class="subtle">{move || if chinese.get() { "显示服务器文本用途及每次请求的预留金额；服务器文本聊天使用独立面板。报价可能变化，须在发送前重新确认。" } else { "Shows server text usages and per-request reservation; server text chat uses a separate panel. Quotes may change and must be reconfirmed before sending." }}</p>
                <button disabled=move || pending.get() || !signed_in.get() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    pending.set(true); owner.set(None); quotes.set(Vec::new()); message.set(String::new());
                    spawn_local(async move {
                        let result = async {
                            let response = request("GET", "/api/models", None, Some(current.token.as_str())).await?.ok_or(())?;
                            parse_quotes(&response)
                        }.await;
                        let same = session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id));
                        if same {
                            match result { Ok(value) => { quotes.set(value); owner.set(Some(current.id)); }, Err(()) => message.set("无法获取服务器模型 / Unable to load server models".into()) }
                        }
                        pending.set(false);
                    });
                }>{move || if chinese.get() { "刷新模型用途" } else { "Refresh model usages" }}</button>
                <button disabled=move || pending.get() || !signed_in.get() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    pending.set(true); budget_owner.set(None); budget.set(None); message.set(String::new());
                    spawn_local(async move {
                        let result = async {
                            let response = request("GET", "/api/budget", None, Some(current.token.as_str())).await?.ok_or(())?;
                            parse_budget(&response)
                        }.await;
                        let same = session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id));
                        if same {
                            match result { Ok(value) => { budget.set(Some(value)); budget_owner.set(Some(current.id)); }, Err(()) => message.set("无法获取服务器额度 / Unable to load server budget".into()) }
                        }
                        pending.set(false);
                    });
                }>{move || if chinese.get() { "刷新服务和用户额度" } else { "Refresh service and user budget" }}</button>
                <p class="subtle">{move || if chinese.get() { "未结算请求按请求 ID 分页，而非时间；新增记录可能需要刷新第一页。in_flight 不表示供应商仍在处理，须由本地操作员核账。" } else { "Pending requests are paged by request ID, not time; refresh the first page for new records. In-flight does not mean the provider is still processing; the local operator must reconcile charges." }}</p>
                <button disabled=move || pending.get() || !signed_in.get() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    pending.set(true); page_owner.set(None); pending_page.set(None); message.set(String::new());
                    spawn_local(async move {
                        let result = async { let response = request("GET", "/api/budget/pending", None, Some(current.token.as_str())).await?.ok_or(())?; parse_pending_page(&response, None) }.await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) {
                            match result { Ok(page) => { pending_page.set(Some(page)); page_owner.set(Some(current.id)); }, Err(()) => message.set("无法获取未结算请求 / Unable to load pending requests".into()) }
                        }
                        pending.set(false);
                    });
                }>{move || if chinese.get() { "查询未结算请求" } else { "Load pending requests" }}</button>
                <button disabled=move || pending.get() || !signed_in.get() || !session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id) == page_owner.get())) || pending_page.get().as_ref().is_none_or(|p| p.next.is_none()) on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    if page_owner.get_untracked() != Some(current.id) { return; }
                    let Some(after) = pending_page.get_untracked().and_then(|p| p.next) else { return; };
                    pending.set(true); message.set(String::new());
                    spawn_local(async move {
                        let result = async { let path = format!("/api/budget/pending?after={after}"); let response = request("GET", &path, None, Some(current.token.as_str())).await?.ok_or(())?; parse_pending_page(&response, Some(after)) }.await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) && page_owner.get_untracked() == Some(current.id) {
                            match result { Ok(page) => pending_page.set(Some(page)), Err(()) => message.set("无法获取下一页 / Unable to load next page".into()) }
                        }
                        pending.set(false);
                    });
                }>{move || if chinese.get() { "下一页" } else { "Next page" }}</button>
                {move || {
                    let active = signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id) == page_owner.get()));
                    if active { pending_page.get().map(|page| {
                        if page.items.is_empty() { view! { <p>{if chinese.get() { "此页无未结算请求" } else { "No pending requests on this page" }}</p> }.into_any() }
                        else { page.items.into_iter().map(|item| view! { <p>{format!("{} · {} · {} µUSD · {} · conversation: {} · message: {}", item.request, item.state, item.reserved, item.created_unix, item.conversation.map_or("—".to_owned(), |id| id.to_string()), item.leaf.map_or("—".to_owned(), |id| id.to_string()))}</p> }).collect_view().into_any() }
                    }).into_any() } else { ().into_any() }
                }}
                {move || {
                    let active = signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id) == budget_owner.get()));
                    if active { budget.get().map(|(service, user)| view! {
                        <p>{if chinese.get() { format!("全服务 · 限额 {} · 已花费 {} · 已预留 {} 微美元", service.limit, service.spent, service.reserved) } else { format!("Service · limit {} · spent {} · reserved {} µUSD", service.limit, service.spent, service.reserved) }}</p>
                        <p>{if chinese.get() { format!("用户 · 限额 {} · 已花费 {} · 已预留 {} 微美元", user.limit, user.spent, user.reserved) } else { format!("User · limit {} · spent {} · reserved {} µUSD", user.limit, user.spent, user.reserved) }}</p>
                    }).into_any() } else { ().into_any() }
                }}
                {move || {
                    let active = signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id) == owner.get()));
                    if active { quotes.get().into_iter().map(|q| view! { <p>{format!("{} · {} ({}) · {} µUSD", q.usage, q.name, q.model_id, q.reservation_microusd)}</p> }).collect_view().into_any() } else { ().into_any() }
                }}
                <p role="status">{move || if signed_in.get() { message.get() } else { String::new() }}</p>
            </section>
        }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::ServerModels;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn quote() -> Value {
        json!({"usage":"conversation", "capability":"chat", "name":"Test", "model_id":"model", "quote_id":"c1ad4e92-2f96-4019-a293-36fe62f67ff0", "reservation_microusd":10, "settlement":"manual"})
    }
    #[test]
    fn validates_pending_pages_and_cursor_order() {
        let first = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let second = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
        let item = |id| json!({"request_id":id,"conversation_id":null,"leaf_id":null,"state":"in_flight","reserved_microusd":5,"created_unix":10});
        assert_eq!(
            parse_pending_page(&json!({"items":[item(first)],"next":first}), None)
                .unwrap()
                .next,
            Some(first)
        );
        assert!(parse_pending_page(&json!({"items":[item(first)],"next":second}), None).is_err());
        assert!(
            parse_pending_page(&json!({"items":[item(first)],"next":null}), Some(first)).is_err()
        );
        assert!(
            parse_pending_page(
                &json!({"items":[item(second),item(first)],"next":null}),
                None
            )
            .is_err()
        );
        let mut bad = item(first);
        bad["state"] = json!("settled");
        assert!(parse_pending_page(&json!({"items":[bad],"next":null}), None).is_err());
        let mut bad = item(first);
        bad["conversation_id"] = json!(first);
        assert!(parse_pending_page(&json!({"items":[bad],"next":null}), None).is_ok());
    }
    #[test]
    fn validates_both_budget_balances() {
        let balance = json!({"limit_microusd": 100, "spent_microusd": 20, "reserved_microusd": 10});
        assert_eq!(
            parse_budget(&json!({"service": balance, "user": balance}))
                .unwrap()
                .1
                .reserved,
            10
        );
        assert!(parse_budget(&json!({"service": balance})).is_err());
        assert!(parse_budget(&json!({"service": balance, "user": {"limit_microusd": -1, "spent_microusd": 0, "reserved_microusd": 0}})).is_err());
    }
    #[test]
    fn rejects_bad_or_ambiguous_quotes() {
        assert_eq!(parse_quotes(&json!({"usages":[quote()]})).unwrap().len(), 1);
        let mut auto_quote = quote();
        auto_quote["settlement"] = json!("auto");
        assert_eq!(
            parse_quotes(&json!({"usages":[auto_quote]})).unwrap().len(),
            1
        );
        assert!(parse_quotes(&json!({"usages":[quote(),quote()]})).is_err());
        for (key, value) in [
            ("usage", json!("bad usage")),
            ("capability", json!("audio")),
            ("settlement", json!("automatic")),
            ("reservation_microusd", json!(0)),
            ("quote_id", json!("bad")),
            ("name", json!("bad\nname")),
        ] {
            let mut item = quote();
            item[key] = value;
            assert!(parse_quotes(&json!({"usages":[item]})).is_err());
        }
        assert!(parse_quotes(&json!({"usages":vec![quote(); 65]})).is_err());
    }
}
