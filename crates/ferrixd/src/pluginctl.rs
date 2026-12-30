//! Loading, replacing and unloading plugins while the server runs
//! (`ferrixd ctl plugin load|reload|unload <name>`).
//!
//! [`crate::plugin::PluginHost`] changes the plugin itself. What belongs to a
//! plugin outside of the sandbox is done here: its bot, and the commands of
//! that bot. A bot stays connected while its plugin is replaced, unless its
//! `[plugins.bots]` entry changed.

use std::sync::Arc;

use serde_json::{Value, json};
use tracing::{info, warn};

use crate::bot::BotCommand;
use crate::plugin::{Loaded, PluginHost};
use crate::state::Server;

/// Run `load`, `reload` or `unload` on the plugin `name`.
///
/// # Errors
///
/// Returns why nothing changed.
pub async fn run(server: &Arc<Server>, op: &str, name: &str) -> Result<Value, String> {
    let changing = host(server)?.changing.clone();
    let (server, op, name) = (server.clone(), op.to_owned(), name.to_owned());
    // On its own task: a caller that hangs up does not leave it half done.
    let task = tokio::spawn(async move {
        let _one_at_a_time = changing.lock_owned().await;
        let result = match op.as_str() {
            "load" => load(&server, &name).await,
            "reload" => reload(&server, &name).await,
            "unload" => unload(&server, &name).await,
            _ => Err(format!("unknown operation {op}")),
        };
        match &result {
            Ok(_) => {
                info!(event = "plugin.changed", plugin = %name.escape_debug(), %op, "plugin changed at runtime");
                server.notice_opers(&format!("Plugin {name}: {op} by the administrator"));
            }
            Err(err) => {
                warn!(event = "plugin.refused", plugin = %name.escape_debug(), %op, %err, "plugin not changed");
            }
        }
        result
    });
    task.await.map_err(|err| format!("internal error: {err}"))?
}

fn host(server: &Server) -> Result<&PluginHost, String> {
    server
        .plugin_host()
        .ok_or_else(|| "[plugins] was not configured when the server started".to_owned())
}

/// Run `change` where it may take a while: it compiles, reads and writes.
async fn blocking<T: Send + 'static>(
    server: &Arc<Server>,
    name: &str,
    change: fn(&PluginHost, &str) -> anyhow::Result<T>,
) -> Result<T, String> {
    let (server, name) = (server.clone(), name.to_owned());
    tokio::task::spawn_blocking(move || {
        change(host(&server)?, &name).map_err(|err| format!("{err:#}"))
    })
    .await
    .map_err(|err| format!("internal error: {err}"))?
}

fn loaded(op: &str, name: &str, plugin: &Loaded, server: &Server) -> Value {
    json!({
        "plugin": name,
        "result": op,
        "version": plugin.version,
        "grants": plugin.grants,
        "bot": server.bots.config(name).is_some(),
    })
}

async fn load(server: &Arc<Server>, name: &str) -> Result<Value, String> {
    let mut plugin = blocking(server, name, PluginHost::load_live).await?;
    server.apply_plugin_actions(std::mem::take(&mut plugin.described));
    if let Some(config) = host(server)?.bot_config(name) {
        crate::bot::spawn(server, name, &config);
    }
    Ok(loaded("loaded", name, &plugin, server))
}

async fn reload(server: &Arc<Server>, name: &str) -> Result<Value, String> {
    let mut plugin = blocking(server, name, PluginHost::reload_live).await?;
    server.apply_plugin_actions(std::mem::take(&mut plugin.described));
    // Commands that only the old module knew.
    server.bots.retire(name, plugin.instance);
    let wanted = host(server)?.bot_config(name);
    if server.bots.config(name) == wanted {
        let replaced = BotCommand::Replaced(plugin.instance);
        if !server.bots.deliver(name, replaced).await {
            warn!(plugin = %name, "the bot is busy: steps of the old module end later");
        }
        // The new instance has not heard yet that its bot is there.
        if let Some(nick) = server.bots.nick(server, name) {
            crate::bot::tell(server, name, &nick, None);
        }
    } else {
        server.bots.stop(name).await;
        if let Some(config) = &wanted {
            crate::bot::spawn(server, name, config);
        }
    }
    Ok(loaded("reloaded", name, &plugin, server))
}

async fn unload(server: &Arc<Server>, name: &str) -> Result<Value, String> {
    let saved = blocking(server, name, PluginHost::unload_live).await?;
    server.bots.stop(name).await;
    server.bots.retire(name, crate::plugin::next_instance());
    server.bot_lists.touch();
    if !saved {
        warn!(plugin = %name, "the plugin's last changes to its store are not on disk");
    }
    Ok(json!({"plugin": name, "result": "unloaded", "store_saved": saved}))
}
