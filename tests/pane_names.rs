//! One name for each pane (#471, `docs/pane-names.md`).

mod support;

use rusterm::cli::{parse_command, Command};
use serde_json::{json, Value};
use support::slow_app::{empty_home, App};

fn parsed(items: &[&str]) -> Result<(&'static str, Value), String> {
    let mut argv = vec!["rusterm".to_owned()];
    argv.extend(items.iter().map(|s| (*s).to_owned()));
    match parse_command(&argv, None).expect("a command")? {
        Command::Rpc(call) => Ok((call.method, call.params)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_command_line_takes_names_that_start_with_a_dash() {
    for name in ["dev", "-x", "--help"] {
        let (method, params) = parsed(&["tab", "rename", "3", name]).expect(name);
        assert_eq!(method, "tab.rename");
        assert_eq!(params["session_id"], 3);
        assert_eq!(params["session_name"], name);
    }
    let (_, params) = parsed(&["tab", "open", "--session-name=-x"]).unwrap();
    assert_eq!(params["session_name"], "-x");
    let (_, params) = parsed(&["tab", "open", "--session-name", "-x"]).unwrap();
    assert_eq!(params["session_name"], "-x");
    assert!(parsed(&["tab", "rename", "3"]).is_err());
    let (_, params) = parsed(&["msg", "send", "--", "-x", "text"]).unwrap();
    assert_eq!(params["to"], "-x");
    assert_eq!(params["message"], "text");
    let (_, params) = parsed(&["msg", "send", "dev", "--", "text"]).unwrap();
    assert_eq!(params["message"], "-- text");
    let (_, params) = parsed(&["tab", "status", "--", "-x"]).unwrap();
    assert_eq!(params["target"], "-x");
}

#[test]
fn the_mcp_server_has_the_tool_and_names_for_every_agent() {
    let tools = rusterm::mcp::tool_definitions();
    let tool = |name: &str| {
        let all = tools.as_array().unwrap();
        all.iter().find(|t| t["name"] == name).cloned().expect(name)
    };
    let rename = tool("rusterm_rename_tab");
    assert_eq!(
        rename["inputSchema"]["required"],
        json!(["session_id", "session_name"])
    );
    assert!(tool("rusterm_open_tab")["inputSchema"]["properties"]["session_name"].is_object());
    let new = tool("rusterm_new_worktree");
    let said = new["inputSchema"]["properties"]["session_name"].to_string();
    assert!(!said.contains("Only for claude"), "{said}");
}

#[test]
fn a_tab_is_named_at_its_start_and_renamed_and_found() {
    empty_home();
    let mut app = App::open("pane-names");
    let opened = app.call("tab.open", json!({"session_name": "dev", "focus": false}));
    assert_eq!(opened["session_name"], "dev");
    let id = opened["session_id"].clone();
    app.settle();

    let renamed = app.call(
        "tab.rename",
        json!({"session_id": id, "session_name": "-build"}),
    );
    assert_eq!(renamed["session_name"], "-build");
    let found = app.call("tab.status", json!({"target": "-build"}));
    assert_eq!(found["session_id"], id);

    let refused = app.begin(
        "tab.rename",
        json!({"session_id": id, "session_name": "a\rb"}),
    );
    assert!(app.end(&refused).is_err());
    let refused = app.begin("tab.open", json!({"session_name": "a\rb"}));
    assert!(app.end(&refused).is_err());
    assert_eq!(app.ask("tab.list")["tabs"].as_array().unwrap().len(), 2);

    // The name of a reused tab changes too, and a closed one comes back with it.
    let again = app.call(
        "tab.open",
        json!({"reuse_existing": true, "session_name": "-build", "focus": false}),
    );
    assert_eq!(again["session_name"], "-build");
    app.call("tab.close", json!({"target": "-build", "force": true}));
    app.settle();
    app.ask("tab.reopen");
    app.settle();
    let status = app.call("tab.status", json!({"target": "-build"}));
    assert_eq!(status["session_name"], "-build");

    // Two with one name: nothing is typed.
    app.call(
        "tab.open",
        json!({"session_name": "-build", "focus": false}),
    );
    app.settle();
    for (method, params) in [
        (
            "tab.send",
            json!({"target": "-build", "text": "typed-by-name"}),
        ),
        (
            "msg.send",
            json!({"to": "-build", "message": "typed-by-name"}),
        ),
    ] {
        let asked = app.begin(method, params);
        let error = app.end(&asked).unwrap_err();
        assert!(error.contains("ambiguous"), "{error}");
    }
    app.settle();
    for tab in app.ask("tab.list")["tabs"].as_array().unwrap().clone() {
        let read = app.call("tab.read", json!({"session_id": tab["session_id"]}));
        assert!(!read.to_string().contains("typed-by-name"), "{read}");
    }
}
