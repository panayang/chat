//! Explicitly invoked browser-test fixture: loopback only, fake provider, test keys.
//! Never use this executable with production data or expose it to a network.
use chat_auth::{Registration, passkey_registry::PasskeyRegistry};
use chat_budget::Ledger;
use chat_core::conversation::{Content, Conversation};
use chat_server::{
    AppState,
    gateway::{Gateway, Provider, ProviderFuture},
    router,
};
use chat_store::Store;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::{
    net::{Ipv4Addr, SocketAddr},
    str::FromStr,
    sync::Arc,
};
use uuid::Uuid;

struct FakeProvider;
impl Provider for FakeProvider {
    fn generate<'a>(
        &'a self,
        _: &'a chat_core::Model,
        tree: &'a Conversation,
        leaf: Uuid,
        _: u32,
        _: Option<&'a str>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            if tree.get(leaf).is_some_and(|m| {
                m.content
                    .iter()
                    .any(|part| matches!(part, Content::Text { text } if text == "uncertain test"))
            }) {
                return Err(chat_providers::Error::Transport);
            }
            Ok(chat_providers::Response {
                text: "fixture answer".into(),
                refusal: None,
                incomplete: false,
                usage: None,
            })
        })
    }
    fn generate_stream<'a>(
        &'a self,
        model: &'a chat_core::Model,
        tree: &'a Conversation,
        leaf: Uuid,
        limit: u32,
        instructions: Option<&'a str>,
        on_delta: &'a mut (dyn FnMut(chat_providers::DeltaKind, &str) + Send),
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            on_delta(chat_providers::DeltaKind::Text, "fixture provisional");
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            self.generate(model, tree, leaf, limit, instructions).await
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("CHAT_BROWSER_TEST_FIXTURE").as_deref() != Ok("1") {
        return Err(
            "test fixture requires CHAT_BROWSER_TEST_FIXTURE=1; do not use production data".into(),
        );
    }
    let url = std::env::var("CHAT_DATABASE_URL")?;
    let port: u16 = std::env::var("CHAT_PORT")?.parse()?;
    if port == 0 {
        return Err("invalid port".into());
    }
    let options = PgConnectOptions::from_str(&url)?;
    if options.get_host() != "127.0.0.1" || options.get_database() != Some("chat_browser_fixture") {
        return Err("test fixture requires loopback and database chat_browser_fixture".into());
    }
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect_with(options)
        .await?;
    let auth = Registration::new(pool.clone(), [31; 32]);
    let ledger = Ledger::new(pool.clone());
    let store = Store::new(pool, auth.clone(), [32; 32]);
    let passkeys = PasskeyRegistry::new(auth.clone(), "chat.apich.org", "https://chat.apich.org")?;
    let catalog =
        chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))?;
    let model = catalog
        .models
        .get("openai_astra")
        .ok_or("fixture model missing")?
        .clone();
    let gateway = Gateway::new(ledger.clone(), model, Arc::new(FakeProvider), 500, 128)?;
    let state = AppState::new(auth, port)
        .with_store(store)
        .with_ledger(ledger)
        .with_passkeys(passkeys)
        .with_gateway(gateway);
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
