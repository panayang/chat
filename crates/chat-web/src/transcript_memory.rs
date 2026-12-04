//! User-visible transcript index inventory and deletion; never modifies chats.
use chat_core::memory::{MemoryError, MemoryStore, TranscriptEntry};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Message(Uuid),
    Conversation(Uuid),
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Removal {
    owner: Uuid,
    revision: u64,
    target: Target,
    entries: Vec<TranscriptEntry>,
}
fn prepare(memory: &MemoryStore, target: Target) -> Option<Removal> {
    let entries: Vec<_> = memory
        .user_transcripts()
        .filter(|entry| match target {
            Target::Message(id) => entry.message == id,
            Target::Conversation(id) => entry.conversation == id,
        })
        .cloned()
        .collect();
    (!entries.is_empty()).then_some(Removal {
        owner: memory.owner(),
        revision: memory.revision(),
        target,
        entries,
    })
}
fn remove(memory: &mut MemoryStore, prepared: Removal) -> Result<usize, MemoryError> {
    if prepare(memory, prepared.target).as_ref() != Some(&prepared) {
        return Err(MemoryError::StaleSummary);
    }
    match prepared.target {
        Target::Message(id) => {
            memory.user_delete_transcript(id)?;
            Ok(1)
        }
        Target::Conversation(id) => memory.user_forget_conversation(id),
    }
}

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use leptos::prelude::*;
    use std::collections::BTreeMap;

    #[component]
    pub(crate) fn TranscriptMemory(
        memory: RwSignal<MemoryStore>,
        chinese: RwSignal<bool>,
        status: RwSignal<String>,
        disabled: Signal<bool>,
    ) -> impl IntoView {
        let conversation = RwSignal::new(String::new());
        let message = RwSignal::new(String::new());
        let prepared = RwSignal::new(None::<Removal>);
        view! { <section class="panel-card">
            <h3 class="panel-title">{move || if chinese.get() { "管理已索引的对话记忆" } else { "Manage indexed transcript memory" }}</h3>
            <p class="subtle">{move || if chinese.get() { "删除索引不会删除原始对话；删除会使 L1 总结失效。更改仅保存在当前页面，请重新导出加密记忆以保存。" } else { "Deleting an index does not delete the original chat. Deletion invalidates the L1 summary. Changes remain in this page; export encrypted memory again to save them." }}</p>
            <label>{move || if chinese.get() { "对话" } else { "Conversation" }}
                <select aria-label="Indexed conversation" disabled=move || disabled.get() prop:value=move || conversation.get() on:change=move |ev| { conversation.set(event_target_value(&ev)); message.set(String::new()); prepared.set(None); }>
                    <option value="">"—"</option>
                    {move || {
                        let counts = memory.with(|store| { let mut counts = BTreeMap::<Uuid,usize>::new(); for item in store.user_transcripts() { *counts.entry(item.conversation).or_default() += 1; } counts });
                        counts.into_iter().map(|(id,count)| { let value=id.to_string(); view! { <option value=value>{format!("{id} · {count}")}</option> } }).collect_view()
                    }}
                </select>
            </label>
            <label>{move || if chinese.get() { "消息" } else { "Message" }}
                <select aria-label="Indexed message" disabled=move || disabled.get() || conversation.get().is_empty() prop:value=move || message.get() on:change=move |ev| { message.set(event_target_value(&ev)); prepared.set(None); }>
                    <option value="">"—"</option>
                    {move || {
                        let selected = Uuid::parse_str(&conversation.get()).ok();
                        memory.with(|store| store.user_transcripts().filter(|item| Some(item.conversation)==selected).map(|item| (item.message, item.role, item.text.chars().take(80).collect::<String>())).collect::<Vec<_>>()).into_iter().map(|(id,role,text)| { let value=id.to_string(); view! { <option value=value>{format!("{role:?} · {text}")}</option> } }).collect_view()
                    }}
                </select>
            </label>
            {move || {
                let selected = Uuid::parse_str(&message.get()).ok();
                let selected_conversation = Uuid::parse_str(&conversation.get()).ok();
                memory.with(|store| store.user_transcripts().find(|item| Some(item.message)==selected && Some(item.conversation)==selected_conversation).map(|item| item.text.clone())).map(|text| view! { <p aria-label="Indexed message text">{text}</p> })
            }}
            <div class="tools">
                <button type="button" disabled=move || disabled.get() || message.get().is_empty() on:click=move |_| {
                    let selected_conversation=Uuid::parse_str(&conversation.get_untracked()).ok();
                    let id=Uuid::parse_str(&message.get_untracked()).ok();
                    let selected=memory.with_untracked(|store| store.user_transcripts().any(|entry| Some(entry.message)==id && Some(entry.conversation)==selected_conversation));
                    prepared.set(if selected { id.and_then(|id| memory.with_untracked(|m| prepare(m,Target::Message(id)))) } else { None });
                }>{move || if chinese.get() { "选择删除此消息索引" } else { "Select this message index for deletion" }}</button>
                <button type="button" disabled=move || disabled.get() || conversation.get().is_empty() on:click=move |_| {
                    let item=Uuid::parse_str(&conversation.get_untracked()).ok().and_then(|id| memory.with_untracked(|m| prepare(m,Target::Conversation(id)))); prepared.set(item);
                }>{move || if chinese.get() { "选择删除此对话全部索引" } else { "Select all indexes of this conversation for deletion" }}</button>
            </div>
            {move || prepared.get().filter(|item| memory.with(|m| prepare(m,item.target).as_ref()==Some(item))).map(|item| view! { <p aria-label="Pending transcript deletion">{match item.target { Target::Message(id) => format!("{}: {id}", if chinese.get() { "待删除消息索引" } else { "Message index to delete" }), Target::Conversation(id) => format!("{}: {id} · {}", if chinese.get() { "待删除对话索引" } else { "Conversation indexes to delete" }, item.entries.len()) }}</p> })}
            {move || prepared.get().filter(|item| memory.with(|m| prepare(m,item.target).as_ref()!=Some(item))).map(|_| view! { <p>{if chinese.get() { "记忆已改变，请重新选择。" } else { "Memory changed; select again." }}</p> })}
            <button type="button" disabled=move || disabled.get() || prepared.get().is_none_or(|item| memory.with(|m| prepare(m,item.target)!=Some(item))) on:click=move |_| {
                let Some(item)=prepared.get_untracked() else { return; }; prepared.set(None);
                let target=item.target; let mut result=Err(MemoryError::InvalidInput); memory.update(|store| result=remove(store,item));
                if result.is_ok() { message.set(String::new()); if matches!(target,Target::Conversation(_)) { conversation.set(String::new()); } }
                status.set(if result.is_ok() { "索引已删除，L1 已失效；请重新导出记忆 / Index removed and L1 invalidated; export memory again" } else { "记忆已改变或索引不存在，请重新选择 / Memory changed or index missing; select again" }.into());
            }>{move || if chinese.get() { "确认删除索引" } else { "Confirm index deletion" }}</button>
        </section> }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::TranscriptMemory;

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::{
        MemoryPermissions, Storage,
        conversation::{Content, Conversation, MemoryPolicy, Role},
        memory::MemoryAccess,
    };
    fn add(memory: &mut MemoryStore, tree: &mut Conversation, text: &str) -> (Uuid, Uuid) {
        let policy = MemoryPolicy {
            read: true,
            write: true,
        };
        let user = tree
            .append(
                None,
                Role::User,
                vec![Content::Text { text: text.into() }],
                policy,
            )
            .unwrap();
        let reply = tree
            .append(
                Some(user),
                Role::Assistant,
                vec![Content::Text {
                    text: "response".into(),
                }],
                policy,
            )
            .unwrap();
        let yes = MemoryPermissions {
            read: true,
            write: true,
        };
        memory
            .index_transcript_turn(
                tree,
                reply,
                MemoryAccess {
                    storage: Storage::Local,
                    conversation: yes,
                    prompt: yes,
                },
            )
            .unwrap();
        (user, reply)
    }
    #[test]
    fn deletion_revalidates_revision_and_does_not_change_original_chat() {
        let mut memory = MemoryStore::new(Uuid::new_v4());
        memory.set_enabled(true).unwrap();
        let mut tree = Conversation::new("chat");
        let (user, reply) = add(&mut memory, &mut tree, "first");
        let selected = prepare(&memory, Target::Message(user)).unwrap();
        let snapshot = memory.to_json().unwrap();
        let modified = snapshot.replace("first", "different");
        let mut divergent = MemoryStore::from_json(memory.owner(), &modified).unwrap();
        assert_eq!(divergent.revision(), memory.revision());
        assert_eq!(
            remove(&mut divergent, selected.clone()),
            Err(MemoryError::StaleSummary)
        );
        add(&mut memory, &mut tree, "other branch");
        assert_eq!(
            remove(&mut memory, selected),
            Err(MemoryError::StaleSummary)
        );
        assert_eq!(memory.user_transcripts().count(), 4);
        let selected = prepare(&memory, Target::Message(user)).unwrap();
        assert_eq!(remove(&mut memory, selected), Ok(1));
        assert!(tree.get(user).is_some() && tree.get(reply).is_some());
        let all = prepare(&memory, Target::Conversation(tree.id)).unwrap();
        assert_eq!(all.entries.len(), 3);
        assert_eq!(remove(&mut memory, all), Ok(3));
        assert!(tree.get(user).is_some() && tree.get(reply).is_some());
        assert_eq!(memory.user_transcripts().count(), 0);
    }
}
