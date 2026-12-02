//! `cc-mesh` executable: CortexManage's `mesh@1` plugin. The mesh itself is the standard's
//! (`cortex_mesh`); this app declares what it is and adds to its card what only it knows.

use cc_protocol::contracts::{agents, container, mesh::Card, own};
use cc_protocol::{BoxFuture, Ctx};
use serde_json::{Value, json};
use std::time::Duration;

/// How long the card waits for one of this app's plugins to answer.
const ASK_WAIT: Duration = Duration::from_secs(5);

/// CortexManage, as the mesh shows and treats it.
fn config() -> cortex_mesh::Config {
    cortex_mesh::Config {
        software: "cortexmanage".to_owned(),
        app: "CortexManage".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        sharing_priority: 5,
        hands_over: true,
        default_tag: own::DEFAULT_TAG.to_owned(),
        relays: vec!["https://relay.athlera.ai".to_owned()],
        lends: Vec::new(),
    }
}

/// One of this app's plugins, asked for the card; None when it is not there or does not answer.
async fn ask(ctx: &Ctx, method: &str) -> Option<Value> {
    tokio::time::timeout(ASK_WAIT, ctx.call(method, json!({}))).await.ok()?.ok()
}

/// What the card says of this computer that the standard does not read: the agents scheduler's
/// limit and whether containers run here.
fn amend<'a>(ctx: &'a Ctx, card: &'a mut Card) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        card.agent_limit = ask(ctx, agents::methods::SCHEDULER).await.and_then(|value| value.get("max_parallel").and_then(Value::as_u64)).unwrap_or(0) as u32;
        card.docker = ask(ctx, container::methods::LIST).await.is_some();
    })
}

fn main() {
    cortex_mesh::frame::main(config(), env!("CARGO_PKG_NAME"), Some(amend));
}
