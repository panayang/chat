//! Explicit per-reply budget approval for desktop speech synthesis.
use super::{Chat, Message as AppMessage, Role};
use iced::{
    Element, Task,
    widget::{button, column, text},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone)]
pub enum Message {
    Budget(super::tool_budget::Message),
}
#[derive(Default)]
pub struct State {
    selected: Option<(Uuid, Uuid)>,
    budget: super::tool_budget::State,
}
impl State {
    pub fn clear(&mut self) {
        self.selected = None;
        self.budget.clear_approval();
    }
    pub fn selected(&self, chat: &Chat) -> Option<Uuid> {
        self.selected
            .filter(|(conversation, _)| *conversation == chat.conversation.id)
            .map(|(_, id)| id)
    }
}
fn fingerprint(chat: &Chat) -> Option<[u8; 32]> {
    let state = &chat.speech_budget;
    let (limit, maximum) = state.budget.settings()?;
    let id = state.selected(chat)?;
    let message = chat.conversation.get(id)?;
    if message.role != Role::Assistant {
        return None;
    }
    let source = super::text_content(message);
    if source.trim().is_empty()
        || source.len() > 64 * 1024
        || chat_providers::deepseek_tts_character_estimate(&source) > 10_000
    {
        return None;
    }
    let model_key = chat.speech_model.as_ref()?;
    let model = chat.catalog.models.get(model_key)?;
    if chat.speech_key.trim().is_empty() || !chat_providers::supports(model, super::Capability::Tts)
    {
        return None;
    }
    let data = serde_json::json!({"task":"tts","conversation":chat.conversation.id,"message":id,"text":source,"model":model_key,"provider":model.provider,"protocol":model.protocol,"endpoint":model.endpoint,"voice":format!("{:?}",chat.speech_voice),"limit":limit,"maximum":maximum});
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&data).ok()?);
    hash.update(chat.speech_key.as_bytes());
    Some(hash.finalize().into())
}
/// Selecting a different reply does not send anything.
pub fn select(chat: &mut Chat, id: Uuid) {
    if chat.speech_budget.selected(chat) != Some(id) {
        chat.speech_budget.budget.clear_approval();
    }
    chat.speech_budget.selected = Some((chat.conversation.id, id));
    chat.speech_open = true;
}
pub fn consume(chat: &mut Chat, id: Uuid) -> Result<(i64, i64), &'static str> {
    if chat.speech_budget.selected(chat) != Some(id) {
        select(chat, id);
        return Err(
            "已选择回复；请在朗读设置核实费用并开始 / Reply selected; verify the speech budget and start in speech settings",
        );
    }
    let fingerprint = fingerprint(chat);
    chat.speech_budget.budget.consume(fingerprint)
}
pub fn update(chat: &mut Chat, message: Message) -> Task<AppMessage> {
    match message {
        Message::Budget(event) if chat.speech_task.is_none() => {
            let fingerprint = fingerprint(chat);
            super::tool_budget::update(
                &mut chat.speech_budget.budget,
                event,
                "tts",
                fingerprint,
                &mut chat.status,
            )
            .map(|event| AppMessage::SpeechBudget(Message::Budget(event)))
        }
        _ => Task::none(),
    }
}
pub fn view(chat: &Chat) -> Element<'_, AppMessage> {
    let zh = chat.chinese;
    let state = &chat.speech_budget;
    let mut panel=column![text(if zh { "点击回复旁的朗读先选择内容；声音、模型或文本变化后须重新确认。上界由用户核实，失败或取消保留预留。" } else { "Choose a reply using its Read aloud button; changes to voice, model or text require reconfirmation. Verify the bound; failure or cancellation keeps the reservation." }).size(12)].spacing(6);
    if let Some(id) = state.selected(chat) {
        if let Some(message) = chat.conversation.get(id) {
            let preview: String = super::text_content(message).chars().take(120).collect();
            panel = panel.push(
                text(format!(
                    "{}: {preview}",
                    if zh { "已选择" } else { "Selected" }
                ))
                .size(12),
            );
        }
        panel = panel.push(
            super::tool_budget::view(
                &state.budget,
                zh,
                if zh { "朗读" } else { "Speech" },
                fingerprint(chat),
                chat.speech_task.is_some(),
            )
            .map(|event| AppMessage::SpeechBudget(Message::Budget(event))),
        );
        panel = panel.push(
            button(if zh {
                "朗读所选回复"
            } else {
                "Read selected reply"
            })
            .on_press_maybe(chat.speech_task.is_none().then_some(AppMessage::Speak(id))),
        );
    }
    panel.into()
}
#[cfg(test)]
pub fn approve_for_test(chat: &mut Chat, id: Uuid) {
    select(chat, id);
    super::tool_budget::approve_for_test(&mut chat.speech_budget.budget, [0; 32]);
    chat.speech_budget.budget.clear_approval();
    let _ = update(
        chat,
        Message::Budget(super::tool_budget::Message::Confirm(true)),
    );
    assert!(fingerprint(chat).is_some());
}
#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::conversation::{Content, MemoryPolicy};
    use zeroize::Zeroizing;
    #[test]
    fn speech_confirmation_is_specific_to_reply_voice_and_key() {
        let mut chat = Chat {
            speech_key: Zeroizing::new("key".into()),
            ..Chat::default()
        };
        let policy = MemoryPolicy {
            read: false,
            write: false,
        };
        let user = chat
            .conversation
            .append(
                None,
                Role::User,
                vec![Content::Text {
                    text: "question".into(),
                }],
                policy,
            )
            .unwrap();
        let answer = chat
            .conversation
            .append(
                Some(user),
                Role::Assistant,
                vec![Content::Text {
                    text: "answer".into(),
                }],
                policy,
            )
            .unwrap();
        approve_for_test(&mut chat, answer);
        chat.speech_voice = super::super::SpeechVoice::Tide;
        assert!(consume(&mut chat, answer).is_err());
        chat.speech_voice = super::super::SpeechVoice::Stella;
        assert_eq!(consume(&mut chat, answer).unwrap(), (100, 10));
        chat.speech_key = zeroize::Zeroizing::new("other-key".into());
        assert!(consume(&mut chat, answer).is_err());
    }
}
