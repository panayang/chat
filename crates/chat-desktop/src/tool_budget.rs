//! Shared desktop BYOK per-tool budget configuration and per-request approval.
use iced::{
    Element, Task,
    widget::{button, checkbox, column, row, text, text_input},
};
use uuid::Uuid;

#[derive(Clone)]
pub enum Message {
    Limit(String),
    Maximum(String),
    Apply,
    Refresh,
    Confirm(bool),
    Loaded(Uuid, Result<(i64, i64, i64), String>),
}
#[derive(Default)]
pub struct State {
    limit: String,
    maximum: String,
    balance: Option<(i64, i64, i64)>,
    approved: Option<[u8; 32]>,
    job: Option<Uuid>,
}
impl State {
    pub fn settings(&self) -> Option<(i64, i64)> {
        let (limit, _, maximum) = self.balance?;
        if self.limit.parse::<i64>().ok()? != limit || self.maximum.parse::<i64>().ok()? != maximum
        {
            return None;
        }
        Some((limit, maximum))
    }
    pub fn clear_approval(&mut self) {
        self.approved = None;
    }
    pub fn consume(&mut self, fingerprint: Option<[u8; 32]>) -> Result<(i64, i64), &'static str> {
        if self.job.is_some() || self.approved.is_none() || self.approved != fingerprint {
            return Err(
                "请刷新并确认此请求的费用上界 / Refresh and confirm this request's cost bound",
            );
        }
        let settings = self
            .settings()
            .ok_or("费用设置无效 / Invalid budget settings")?;
        Ok(settings)
    }
}
pub fn update(
    state: &mut State,
    message: Message,
    task: &'static str,
    fingerprint: Option<[u8; 32]>,
    status: &mut String,
) -> Task<Message> {
    match message {
        Message::Limit(value) if state.job.is_none() && value.len() <= 19 => state.limit = value,
        Message::Maximum(value) if state.job.is_none() && value.len() <= 19 => {
            state.maximum = value
        }
        Message::Confirm(value) if state.job.is_none() => {
            state.approved = if value { fingerprint } else { None };
            if value && state.approved.is_none() {
                *status =
                    "先刷新额度并准备有效请求 / Refresh budget and prepare a valid request first"
                        .into();
            }
        }
        Message::Apply | Message::Refresh if state.job.is_none() => {
            state.approved = None;
            let config = if matches!(message, Message::Apply) {
                match (state.limit.parse::<i64>(), state.maximum.parse::<i64>()) {
                    (Ok(limit), Ok(maximum)) if limit >= 0 && maximum > 0 => Some((limit, maximum)),
                    _ => {
                        *status="请输入非负总限额与正数单次上界（微美元） / Enter a nonnegative limit and positive bound (micro-USD)".into();
                        return Task::none();
                    }
                }
            } else {
                None
            };
            let id = Uuid::new_v4();
            state.job = Some(id);
            return Task::perform(
                async move {
                    let ledger = super::imagegen::budget_ledger().await?;
                    if let Some((limit, maximum)) = config {
                        ledger
                            .configure_task(task, limit, maximum)
                            .await
                            .map_err(|e| format!("费用设置失败 / Budget setup failed: {e}"))?;
                    }
                    let (balance, maximum) = ledger.task_settings(task).await.map_err(|e| {
                        format!("费用设置不可用 / Budget settings unavailable: {e}")
                    })?;
                    Ok((balance.limit_microusd, balance.committed_microusd, maximum))
                },
                move |result| Message::Loaded(id, result),
            );
        }
        Message::Loaded(id, result) if state.job == Some(id) => {
            state.job = None;
            match result {
                Ok((limit, committed, maximum)) => {
                    state.limit = limit.to_string();
                    state.maximum = maximum.to_string();
                    state.balance = Some((limit, committed, maximum));
                    *status =
                        "额度已读取；请核实此请求上界 / Budget loaded; verify the request bound"
                            .into();
                }
                Err(error) => {
                    state.balance = None;
                    *status = error;
                }
            }
        }
        _ => {}
    }
    Task::none()
}
pub async fn reserve(
    task: &str,
    id: Uuid,
    limit: i64,
    maximum: i64,
) -> Result<chat_byok_budget::RequestLease, String> {
    let ledger = super::imagegen::budget_ledger().await?;
    let lease = ledger
        .acquire_request_lease(id)
        .map_err(|e| format!("费用请求锁失败 / Budget request lock failed: {e}"))?;
    ledger
        .reserve_task_checked(task, id, limit, maximum)
        .await
        .map_err(|e| format!("费用预留失败 / Budget reservation failed: {e}"))?;
    Ok(lease)
}
pub fn view<'a>(
    state: &'a State,
    zh: bool,
    kind: &str,
    fingerprint: Option<[u8; 32]>,
    busy: bool,
) -> Element<'a, Message> {
    let mut panel = column![
        text(format!(
            "{kind} · {}",
            if zh {
                "共用本机总限额（微美元）"
            } else {
                "shared device limit (micro-USD)"
            }
        ))
        .size(12)
    ]
    .spacing(4);
    panel = panel.push(
        row![
            text_input(if zh { "总限额" } else { "Total limit" }, &state.limit)
                .on_input(Message::Limit),
            text_input(
                if zh {
                    "单次上界"
                } else {
                    "Per-request bound"
                },
                &state.maximum
            )
            .on_input(Message::Maximum),
            button(if zh { "保存" } else { "Save" })
                .on_press_maybe((state.job.is_none() && !busy).then_some(Message::Apply)),
            button(if zh { "刷新" } else { "Refresh" })
                .on_press_maybe((state.job.is_none() && !busy).then_some(Message::Refresh))
        ]
        .spacing(6),
    );
    if let Some((limit, committed, maximum)) = state.balance {
        panel=panel.push(text(format!("已结算与预留 / Settled + reserved: {committed} / {limit} µUSD · {maximum} µUSD/request")).size(12));
    }
    let checked = state.approved.is_some() && state.approved == fingerprint;
    panel = panel.push(
        checkbox(checked)
            .label(if zh {
                "已核实当前请求的费用上界"
            } else {
                "Verified the current request's cost bound"
            })
            .on_toggle(Message::Confirm),
    );
    panel.into()
}
#[cfg(test)]
pub fn approve_for_test(state: &mut State, fingerprint: [u8; 32]) {
    state.limit = "100".into();
    state.maximum = "10".into();
    state.balance = Some((100, 0, 10));
    state.approved = Some(fingerprint);
}
