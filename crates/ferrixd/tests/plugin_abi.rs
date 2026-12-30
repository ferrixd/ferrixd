//! The plugin ABI keeps its promises: plugins built against any supported
//! level load and work with this build.
//!
//! `tests/fixtures/plugin-abi/` holds
//!
//! - `abi-<level>.wat`: a module with every host function and hook of that
//!   level, as the level was released;
//! - `guide-1.1.0.wasm` and `llm-assistant-1.4.0.wasm`: the example plugins of
//!   those releases, compiled from the sources in their tags.
//!
//! **They are frozen.** A failure here means that existing plugins break:
//! change the host, not the fixture. A new ABI level adds a fixture and an
//! entry in `docs/public/plugin-abi.json`
//! (docs/reference/plugin-compatibility.md).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ferrixd::plugin::{
    ABI_VERSION, Action, Capability, DEFAULT_FUEL, Outcome, PluginHost, Verdict, WorldView,
    hook_since, import_since,
};
use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/plugin-abi")
        .join(name)
}

/// The published description of the ABI.
fn published() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/public/plugin-abi.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn supported() -> Vec<u32> {
    published()["supported"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| u32::try_from(v.as_u64().unwrap()).unwrap())
        .collect()
}

struct World;

impl WorldView for World {
    fn channel_members(&self, channel: &str) -> Option<Vec<String>> {
        (channel == "#general").then(|| vec!["alice".to_owned(), "bob".to_owned()])
    }
    fn user_info_json(&self, nick: &str) -> Option<String> {
        (nick == "alice").then(|| r#"{"nick":"alice"}"#.to_owned())
    }
    fn server_info_json(&self) -> String {
        r#"{"name":"irc.test"}"#.to_owned()
    }
    fn channel_info_json(&self, channel: &str) -> Option<String> {
        (channel == "#general").then(|| r##"{"name":"#general"}"##.to_owned())
    }
    fn user_channels(&self, nick: &str) -> Option<Vec<String>> {
        (nick == "alice").then(|| vec!["#general".to_owned()])
    }
}

/// A host that grants `name` everything.
fn granting(name: &str) -> PluginHost {
    let mut host = PluginHost::new(DEFAULT_FUEL);
    let all = Capability::all_names().into_iter().map(str::to_owned);
    host.set_grants(&HashMap::from([(name.to_owned(), all.collect())]));
    host.set_plugin_config(&HashMap::from([(
        name.to_owned(),
        HashMap::from([("greeting".to_owned(), "hi there".to_owned())]),
    )]));
    host.set_http_allow(&HashMap::from([(
        name.to_owned(),
        vec!["api.example".to_owned()],
    )]));
    host
}

/// `abi-<level>.wat`, loaded, with the world it queries.
fn load(level: u32) -> (PluginHost, Arc<dyn WorldView>) {
    let wasm = wat::parse_file(fixture(&format!("abi-{level}.wat"))).unwrap();
    let mut host = granting("frozen");
    host.load_bytes("frozen", &wasm)
        .unwrap_or_else(|err| panic!("a plugin of ABI {level} no longer loads: {err:#}"));
    let world: Arc<dyn WorldView> = Arc::new(World);
    host.set_world(Arc::downgrade(&world));
    (host, world)
}

/// The host functions of `level`, in the order the fixture numbers them.
fn functions(level: u32) -> Vec<String> {
    let text = std::fs::read_to_string(fixture(&format!("abi-{level}.wat"))).unwrap();
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("(import \"ferrix\" \""))
        .map(|l| l.split('"').next().unwrap().to_owned())
        .collect()
}

/// Have the fixture call the host function `name`.
fn call(host: &PluginHost, level: u32, name: &str) -> Outcome {
    let index = functions(level).iter().position(|f| f == name).unwrap();
    let letter = char::from(b'A' + u8::try_from(index).unwrap());
    host.on_channel_message("alice", "#general", &letter.to_string())
}

fn keys(value: &Value) -> BTreeSet<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

#[test]
fn the_published_description_matches_the_host() {
    let doc = published();
    assert_eq!(doc["abi"], ABI_VERSION);
    let levels: BTreeSet<String> = (1..=ABI_VERSION).map(|l| l.to_string()).collect();
    assert_eq!(keys(&doc["levels"]), levels);
    for level in supported() {
        assert!(
            fixture(&format!("abi-{level}.wat")).exists(),
            "ABI {level} is supported, but no fixture tests it"
        );
    }

    let source = include_str!("../src/plugin.rs");
    let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
    // What is linked: `func_wrap("ferrix", "<name>", …)`.
    let compact: String = production.split_whitespace().collect();
    let linked: BTreeSet<String> = compact
        .split(".func_wrap(\"ferrix\",\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().to_owned())
        .collect();
    assert_eq!(keys(&doc["imports"]), linked, "host functions");
    for (name, entry) in doc["imports"].as_object().unwrap() {
        assert_eq!(
            import_since(name).map(u64::from),
            entry["since"].as_u64(),
            "{name}"
        );
        assert_eq!(
            Capability::for_import(name).map(Capability::name),
            entry["capability"].as_str(),
            "{name}"
        );
    }

    let known: BTreeSet<String> = production
        .split('"')
        .filter(|s| s.starts_with("ferrix_on_") && hook_since(s).is_some())
        .map(str::to_owned)
        .collect();
    assert_eq!(keys(&doc["hooks"]), known, "hooks");
    for (name, entry) in doc["hooks"].as_object().unwrap() {
        assert_eq!(
            hook_since(name).map(u64::from),
            entry["since"].as_u64(),
            "{name}"
        );
    }
}

/// Every host function has the published signature: a module that imports it
/// with that type links.
#[test]
fn host_functions_have_the_published_signatures() {
    for (name, entry) in published()["imports"].as_object().unwrap() {
        let types = |key: &str| -> String {
            let list = entry[key].as_array().unwrap();
            list.iter()
                .map(|t| format!(" {}", t.as_str().unwrap()))
                .collect()
        };
        let wat = format!(
            r#"(module
              (import "ferrix" "{name}" (func (param{}) (result{})))
              (memory (export "memory") 1)
              (func (export "alloc") (param i32) (result i32) (i32.const 0)))"#,
            types("params"),
            types("results"),
        );
        granting("p")
            .load_bytes("p", &wat::parse_str(wat).unwrap())
            .unwrap_or_else(|err| panic!("{name}: {err:#}"));
    }
}

/// Each frozen module has everything the published description lists for its
/// level, so nothing of a level goes untested.
#[test]
fn the_frozen_modules_cover_their_level() {
    let doc = published();
    for level in supported() {
        let up_to = |section: &str| -> BTreeSet<String> {
            doc[section]
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, e)| e["since"].as_u64().unwrap() <= u64::from(level))
                .map(|(name, _)| name.clone())
                .collect()
        };
        let imports: BTreeSet<String> = functions(level).into_iter().collect();
        assert_eq!(imports, up_to("imports"), "ABI {level}");
        let text = std::fs::read_to_string(fixture(&format!("abi-{level}.wat"))).unwrap();
        for hook in up_to("hooks") {
            // With v2 exported, v1 would not be called.
            assert!(
                hook == "ferrix_on_message_v2" || text.contains(&format!("(export \"{hook}\")")),
                "ABI {level}: {hook}"
            );
        }
    }
}

#[test]
fn plugins_of_every_level_can_veto() {
    for level in supported() {
        let (host, _world) = load(level);
        let mut outcomes = vec![
            ("join", host.on_join("alice", "#general")),
            ("nick", host.on_nick("alice", "bob")),
            ("topic", host.on_topic("alice", "#general", "t")),
        ];
        if level >= 2 {
            outcomes.extend([
                ("part", host.on_part("alice", "#general", "r")),
                ("kick", host.on_kick("alice", "#general", "bob", "r")),
                ("mode", host.on_mode("alice", "#general", "+m")),
                ("invite", host.on_invite("alice", "#general", "bob")),
            ]);
        }
        if level >= 5 {
            let tags = "+draft/react=x";
            outcomes.push(("tagmsg", host.on_tagmsg("alice", "#general", tags, false)));
        }
        for (hook, outcome) in outcomes {
            assert_eq!(outcome.verdict, Verdict::Block, "ABI {level}: {hook}");
        }
        let traps: u64 = host.stats().iter().map(|s| s.traps).sum();
        assert_eq!(traps, 0, "ABI {level}");
    }
}

/// The JSON of every event keeps the published fields.
#[test]
fn events_have_the_published_fields() {
    let doc = published();
    for level in supported().into_iter().filter(|l| *l >= 2) {
        let (mut host, _world) = load(level);
        host.set_expose_private_messages(true);
        let seen = |host: &PluginHost, hook: &str| {
            let stored = call(host, level, "kv_get").reason.unwrap();
            let fields = doc["hooks"][hook]["fields"].as_array().unwrap();
            let fields = fields.iter().map(|f| f.as_str().unwrap().to_owned());
            assert_eq!(
                keys(&serde_json::from_str(&stored).unwrap()),
                fields.collect::<BTreeSet<_>>(),
                "ABI {level}: {hook}"
            );
        };
        // `ferrix_on_load` reports every grant, more than a reason holds.
        let loaded = call(&host, level, "kv_get").reason.unwrap();
        assert!(
            loaded.starts_with(&format!(
                r#"{{"api":{ABI_VERSION},"plugin":"frozen","granted":["#
            )),
            "{loaded}"
        );

        let _ = host.on_join("alice", "#general");
        seen(&host, "ferrix_on_join");
        let _ = host.on_nick("alice", "bob");
        seen(&host, "ferrix_on_nick");
        let _ = host.on_topic("alice", "#general", "t");
        seen(&host, "ferrix_on_topic");
        let _ = host.on_part("alice", "#general", "r");
        seen(&host, "ferrix_on_part");
        let _ = host.on_kick("alice", "#general", "bob", "r");
        seen(&host, "ferrix_on_kick");
        let _ = host.on_mode("alice", "#general", "+m");
        seen(&host, "ferrix_on_mode");
        let _ = host.on_invite("alice", "#general", "bob");
        seen(&host, "ferrix_on_invite");
        let _ = host.on_private_message("alice", "bob", "hi");
        seen(&host, "ferrix_on_private_message");

        // These only observe: "block" is ignored.
        let observed = host.on_connect("alice", "~a", "host", None);
        assert_eq!(observed.verdict, Verdict::Allow);
        seen(&host, "ferrix_on_connect");
        assert_eq!(host.on_quit("alice", "bye").verdict, Verdict::Allow);
        seen(&host, "ferrix_on_quit");
        if level >= 3 {
            assert_eq!(host.on_away("alice", None).verdict, Verdict::Allow);
            seen(&host, "ferrix_on_away");
            let observed = host.on_account("alice", Some("alice"));
            assert_eq!(observed.verdict, Verdict::Allow);
            seen(&host, "ferrix_on_account");
            assert_eq!(host.on_timer(1).verdict, Verdict::Allow);
            seen(&host, "ferrix_on_timer");
        }
        if level >= 5 {
            let _ = host.on_tagmsg("alice", "#general", "+draft/react=x", false);
            seen(&host, "ferrix_on_tagmsg");
        }
    }
}

#[test]
fn queries_answer_plugins_of_every_level() {
    for level in supported() {
        let (host, _world) = load(level);
        for (name, answer) in [
            ("channel_members", r#"["alice","bob"]"#),
            ("user_info", r#"{"nick":"alice"}"#),
            ("user_channels", r##"["#general"]"##),
            ("channel_info", r##"{"name":"#general"}"##),
            ("server_info", r#"{"name":"irc.test"}"#),
            ("config_get", "hi there"),
        ] {
            if import_since(name).unwrap() <= level {
                let outcome = call(&host, level, name);
                assert_eq!(outcome.verdict, Verdict::Block, "ABI {level}: {name}");
                assert_eq!(outcome.reason.as_deref(), Some(answer), "ABI {level}");
            }
        }
        for name in ["log", "now_ms", "kv_set", "log_at", "random_bytes"] {
            if import_since(name).unwrap() <= level {
                let outcome = call(&host, level, name);
                assert_eq!(outcome.verdict, Verdict::Allow, "ABI {level}: {name}");
            }
        }
        if level >= 2 {
            // The fixture passes on the message it got: the letter itself.
            let rewritten = call(&host, level, "set_text").replacement;
            assert_eq!(rewritten.as_deref(), Some("B"), "ABI {level}");
            let blocked = call(&host, level, "set_reason");
            assert_eq!(blocked.verdict, Verdict::Block, "ABI {level}");
            assert_eq!(blocked.reason.as_deref(), Some("C"), "ABI {level}");
        }
        let traps: u64 = host.stats().iter().map(|s| s.traps).sum();
        assert_eq!(traps, 0, "ABI {level}");
    }
}

#[test]
fn actions_work_for_plugins_of_every_level() {
    let s = str::to_owned;
    let expected = [
        (
            "send_notice",
            Action::Notice {
                target: s("alice"),
                text: s("hello"),
            },
        ),
        (
            "send_message",
            Action::Message {
                target: s("#general"),
                text: s("hello"),
            },
        ),
        (
            "kick",
            Action::Kick {
                channel: s("#general"),
                nick: s("alice"),
                reason: s("because"),
            },
        ),
        (
            "set_mode",
            Action::Mode {
                channel: s("#general"),
                flags: s("+b"),
                args: vec![s("bad!*@*")],
            },
        ),
        (
            "set_topic",
            Action::Topic {
                channel: s("#general"),
                text: s("hello"),
            },
        ),
        (
            "kline",
            Action::Kline {
                mask: s("*!*@bad.example"),
                reason: s("because"),
                set_by: s("plugin:frozen"),
            },
        ),
        (
            "gline",
            Action::Gline {
                mask: s("*!*@bad.example"),
                reason: s("because"),
                set_by: s("plugin:frozen"),
            },
        ),
        (
            "connect",
            Action::Connect {
                plugin: s("frozen"),
                name: s("peer.example"),
            },
        ),
        (
            "squit",
            Action::Squit {
                plugin: s("frozen"),
                server: s("peer.example"),
                reason: s("because"),
            },
        ),
        (
            "http_request",
            Action::Http {
                plugin: s("frozen"),
                id: 1,
                method: s("GET"),
                url: s("https://api.example/x"),
                headers: Vec::new(),
                body: None,
            },
        ),
        (
            "bot_join",
            Action::BotJoin {
                plugin: s("frozen"),
                channel: s("#general"),
            },
        ),
        (
            "bot_part",
            Action::BotPart {
                plugin: s("frozen"),
                channel: s("#general"),
                reason: s("because"),
            },
        ),
        (
            "bot_say",
            Action::BotSay {
                plugin: s("frozen"),
                target: s("#general"),
                text: s("hi"),
                reply_to: Some(s("m1")),
                notice: false,
                context: None,
                workflow: None,
            },
        ),
        (
            "bot_workflow",
            Action::BotWorkflow {
                plugin: s("frozen"),
                report: Box::new(
                    ferrixd::bottools::Report::parse(
                        r##"{"workflow":"w","state":"start","target":"#c"}"##,
                    )
                    .unwrap(),
                ),
            },
        ),
        (
            "bot_commands",
            Action::BotCommands {
                plugin: s("frozen"),
                instance: 0,
                list: ferrixd::botcmds::List::parse(
                    r#"{"commands":[{"name":"hi","description":"Say hi","contexts":["pm"]}]}"#,
                )
                .unwrap(),
            },
        ),
    ];
    // Every function that needs a capability is in the list.
    let gated = published()["imports"]
        .as_object()
        .unwrap()
        .values()
        .filter(|e| e["capability"].is_string())
        .count();
    assert_eq!(expected.len(), gated);
    for level in supported() {
        let (host, _world) = load(level);
        for (name, action) in &expected {
            if import_since(name).unwrap() <= level {
                let mut outcome = call(&host, level, name);
                assert_eq!(outcome.verdict, Verdict::Allow, "ABI {level}: {name}");
                // Another number each time the plugin is loaded.
                for action in &mut outcome.actions {
                    match action {
                        Action::BotCommands { instance, .. } => *instance = 0,
                        Action::BotWorkflow { report, .. } => report.instance = 0,
                        _ => {}
                    }
                }
                assert_eq!(
                    outcome.actions,
                    std::slice::from_ref(action),
                    "ABI {level}: {name}"
                );
            }
        }
    }
}

/// The example from the plugin guide of 1.1.0, compiled as that guide says.
/// Its `alloc` hands out new memory for every event, which the guide has
/// advised against since 1.2.0; it has to keep working all the same.
#[test]
fn the_guide_s_example_of_1_1_0_works() {
    let mut host = PluginHost::new(DEFAULT_FUEL);
    let path = fixture("guide-1.1.0.wasm");
    let wasm = std::fs::read(&path).unwrap();
    host.load_package(&path, "guide", &wasm).unwrap();
    let verdict = |text: &str| host.on_channel_message("a", "#c", text).verdict;
    assert_eq!(verdict("Buy gold, it is cheap"), Verdict::Allow);
    assert_eq!(verdict("Buy Cheap Gold now"), Verdict::Block);
}

/// The example plugin of 1.4.0, with its manifest: it asks the API when it is
/// mentioned, and says the answer.
#[test]
fn the_llm_assistant_of_1_4_0_works() {
    let path = fixture("llm-assistant-1.4.0.wasm");
    let wasm = std::fs::read(&path).unwrap();
    let mut host = granting("llm-assistant-1.4.0");
    host.set_plugin_config(&HashMap::from([(
        "llm-assistant-1.4.0".to_owned(),
        HashMap::from([
            ("model".to_owned(), "m".to_owned()),
            ("api_key".to_owned(), "k".to_owned()),
            ("endpoint".to_owned(), "https://api.example/v1".to_owned()),
        ]),
    )]));
    host.load_package(&path, "llm-assistant-1.4.0", &wasm)
        .unwrap();
    let asked = host.on_bot_message(
        "llm-assistant-1.4.0",
        r##"{"source":"alice","account":null,"target":"#help","channel":"#help","private":false,"text":"helper: why?","msgid":"m7"}"##,
    );
    let [Action::Http { id, url, body, .. }] = &asked.actions[..] else {
        panic!("{:?}", asked.actions);
    };
    assert_eq!(url, "https://api.example/v1");
    assert!(body.as_ref().unwrap().contains("alice asks: why?"));
    let answer = serde_json::json!({
        "id": id, "status": 200, "headers": {},
        "body": r#"{"choices":[{"message":{"content":"Because."}}]}"#,
    });
    let said = host.on_http_response("llm-assistant-1.4.0", *id, &answer.to_string());
    assert_eq!(
        said.actions,
        [Action::BotSay {
            plugin: "llm-assistant-1.4.0".to_owned(),
            target: "#help".to_owned(),
            text: "Because.".to_owned(),
            reply_to: Some("m7".to_owned()),
            notice: false,
            context: None,
            workflow: None,
        }]
    );
}

fn bare(extra: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(module {extra}
          (memory (export "memory") 1)
          (func (export "alloc") (param i32) (result i32) (i32.const 0)))"#
    ))
    .unwrap()
}

/// A plugin for a newer server is refused with a message that says so.
#[test]
fn a_function_of_a_newer_abi_is_named_when_the_plugin_is_refused() {
    let wasm = bare(r#"(import "ferrix" "teleport" (func))"#);
    let err = PluginHost::new(DEFAULT_FUEL)
        .load_bytes("p", &wasm)
        .unwrap_err()
        .to_string();
    assert!(err.contains("ferrix.teleport"), "{err}");
    assert!(err.contains(&format!("plugin ABI {ABI_VERSION}")), "{err}");
}

/// A hook of a newer ABI is an optional export: the plugin still loads.
#[test]
fn an_unknown_hook_does_not_keep_a_plugin_from_loading() {
    let wasm =
        bare(r#"(func (export "ferrix_on_teleport") (param i32 i32) (result i32) (i32.const 1))"#);
    PluginHost::new(DEFAULT_FUEL)
        .load_bytes("p", &wasm)
        .unwrap();
}

#[test]
fn inspect_reports_the_abi_a_module_needs() {
    let dir = tempfile::tempdir().unwrap();
    let inspect = |name: &str, wasm: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, wasm).unwrap();
        ferrixd::pluginpkg::inspect(&path).unwrap()
    };
    for level in supported() {
        let wasm = wat::parse_file(fixture(&format!("abi-{level}.wat"))).unwrap();
        let report = inspect("frozen.wasm", &wasm);
        assert_eq!(report.min_abi, level);
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert!(report.notes.is_empty(), "{:?}", report.notes);
    }

    let report = inspect(
        "newer.wasm",
        &bare(r#"(import "wasi_snapshot_preview1" "fd_write" (func))"#),
    );
    assert!(report.problems[0].contains("wasi_snapshot_preview1.fd_write"));

    let report = inspect(
        "typo.wasm",
        &bare(
            r#"(func (export "ferrix_on_mesage") (param i32 i32) (result i32) (i32.const 0))
               (func (export "ferrix_on_join") (param i32) (result i32) (i32.const 0))"#,
        ),
    );
    assert!(report.problems.is_empty(), "it loads");
    assert_eq!(report.notes.len(), 2, "{:?}", report.notes);

    let report = inspect(
        "incomplete.wasm",
        &wat::parse_str("(module (memory 1))").unwrap(),
    );
    assert_eq!(report.problems.len(), 2, "{:?}", report.problems);

    std::fs::write(
        dir.path().join("frozen.plugin.toml"),
        "name = \"frozen\"\nversion = \"1\"\nabi = 2\n",
    )
    .unwrap();
    let wasm = wat::parse_file(fixture("abi-3.wat")).unwrap();
    let report = inspect("frozen.wasm", &wasm);
    assert!(report.notes[0].contains("ABI 3"), "{:?}", report.notes);
}
