//! Port of TS `test/worker-models.ts`: the model catalogue (settings.workerModels) and spawn's
//! choice of model and thinking level: defaults per model, explicit levels win, validation with
//! the catalogue in the error, the catalogue for the boss's prompt, the initial catalogue from
//! pi's enabledModels, a resumed worker keeping its model. No agents.
mod common;

use common::{Checks, TestEnv, http, http_get};
use perch_core::launch::write_run;
use perch_core::store::{load_settings, worker_choice, worker_menu};
use perch_types::{AvailableModel, ModelChoice, Settings, WorkerModel};
use serde_json::json;

fn wm(model: &str, thinking: &str, note: Option<&str>) -> WorkerModel {
    WorkerModel {
        model: model.into(),
        thinking: thinking.into(),
        note: note.map(str::to_string),
    }
}

fn catalogue(base: Settings) -> Settings {
    Settings {
        worker: ModelChoice {
            model: "anthropic/claude-opus-5-5".into(),
            thinking: "high".into(),
        },
        worker_models: vec![
            wm("anthropic/claude-opus-5-5", "", None),
            wm("mistral/zai-glm-5-3", "max", None),
            wm("openai-codex/gpt-6.1-sol", "xhigh", None),
            wm("mistral/deepseek-v4-1-flash-1017", "max", None),
            wm(
                "anthropic/claude-fable-5-2",
                "xhigh",
                Some("CAD and 3D work\nslow, use only for geometry"),
            ),
        ],
        ..base
    }
}

fn available() -> Vec<AvailableModel> {
    let all = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    let m = |id: &str, t: &[&str]| AvailableModel {
        id: id.into(),
        provider: id.split('/').next().unwrap().into(),
        name: id.into(),
        reasoning: true,
        thinking: t.iter().map(|s| s.to_string()).collect(),
        context_window: None,
    };
    vec![
        m(
            "anthropic/claude-opus-5-5",
            &["off", "low", "medium", "high", "xhigh", "max"],
        ),
        m("mistral/zai-glm-5-3", &["off", "low", "high", "max"]),
        m("openai-codex/gpt-6.1-sol", &all),
        m("mistral/deepseek-v4-1-flash-1017", &all),
        m("anthropic/claude-fable-5-2", &all),
        m("zai/glm-5.3", &["off", "low", "high", "max"]),
    ]
}

#[test]
fn worker_model_choice() {
    let env = TestEnv::new("worker-models");
    std::fs::write(
        env.pi_dir.join("settings.json"),
        json!({ "enabledModels": ["anthropic/claude-opus-5-5:medium", "mistral/zai-glm-5-3:max", "openai-codex/gpt-*", "openai-codex/gpt-6.1-sol"],
            "modelThinkingLevels": { "openai-codex/gpt-6.1-sol": "xhigh" } })
        .to_string(),
    )
    .unwrap();
    env.apply_to_process();
    let paths = env.paths();
    let mut ck = Checks::default();

    let from_pi = load_settings(&paths).worker_models;
    ck.ok(
        from_pi
            == vec![
                wm("anthropic/claude-opus-5-5", "medium", None),
                wm("mistral/zai-glm-5-3", "max", None),
                wm("openai-codex/gpt-6.1-sol", "xhigh", None),
            ],
        format!("no menu yet: taken from pi's enabledModels (patterns skipped): {from_pi:?}"),
    );

    let s = catalogue(load_settings(&paths));
    let av = available();
    let pick = |m: Option<&str>, t: Option<&str>| worker_choice(&s, m, t, Some(&av));
    let p = pick(None, None).unwrap();
    ck.ok(
        (p.model.as_str(), p.thinking.as_str()) == ("anthropic/claude-opus-5-5", "high"),
        "nothing given: the worker setting",
    );
    ck.ok(
        pick(Some("mistral/deepseek-v4-1-flash-1017"), None)
            .unwrap()
            .thinking
            == "max",
        "DeepSeek without a level: max from the menu",
    );
    ck.ok(
        pick(Some("mistral/zai-glm-5-3"), None).unwrap().thinking == "max"
            && pick(Some("openai-codex/gpt-6.1-sol"), None)
                .unwrap()
                .thinking
                == "xhigh",
        "GLM max, GPT-6.1 Sol xhigh",
    );
    ck.ok(
        pick(Some("anthropic/claude-opus-5-5"), None)
            .unwrap()
            .thinking
            == "high",
        "Opus with an empty menu level: the worker setting",
    );
    ck.ok(
        pick(Some("mistral/deepseek-v4-1-flash-1017"), Some("low"))
            .unwrap()
            .thinking
            == "low",
        "an explicit level wins over the menu",
    );
    ck.ok(
        pick(Some("zai/glm-5.3"), None).unwrap().thinking == "high",
        "a model pi has but not on the menu: allowed, worker setting",
    );
    let mut s2 = s.clone();
    s2.worker.thinking = "xhigh".into();
    let fit = worker_choice(&s2, Some("zai/glm-5.3"), None, Some(&av)).unwrap();
    ck.ok(
        fit.thinking == "high" && fit.note.as_deref().unwrap_or("").contains("no \"xhigh\""),
        format!(
            "a default level the model lacks: the nearest lower one ({:?})",
            fit.note
        ),
    );
    let e = pick(Some("deepseek"), None).unwrap_err();
    ck.ok(
        e.starts_with("unknown model \"deepseek\"")
            && e.contains("mistral/deepseek-v4-1-flash-1017 · thinking max")
            && e.contains("claude-fable-5-2 · thinking xhigh\n  CAD and 3D work"),
        format!("unknown model: error lists the catalogue: {e}"),
    );
    let e = pick(Some("mistral/zai-glm-5-3"), Some("xhigh")).unwrap_err();
    ck.ok(
        e.contains("has thinking levels off, low, high, max"),
        format!("a level the model does not have: {e}"),
    );
    let e = pick(None, Some("turbo")).unwrap_err();
    ck.ok(
        e.contains("thinking must be one of"),
        format!("not a level at all: {e}"),
    );
    ck.ok(
        worker_choice(&s, Some("new/model"), None, None)
            .unwrap()
            .model
            == "new/model",
        "without a model list (no pi registry): not validated",
    );
    let stale: Vec<AvailableModel> = av
        .iter()
        .filter(|m| !m.id.starts_with("mistral/"))
        .cloned()
        .collect();
    ck.ok(
        worker_choice(
            &s,
            Some("mistral/deepseek-v4-1-flash-1017"),
            None,
            Some(&stale),
        )
        .unwrap()
        .thinking
            == "max",
        "a menu model missing from a stale model list: still allowed, menu level",
    );

    let menu = worker_menu(&s);
    ck.ok(
        menu.split('\n').count() == 7
            && menu.starts_with("- anthropic/claude-opus-5-5 · thinking high · the default\n- mistral/zai-glm-5-3 · thinking max\n")
            && menu.ends_with("- anthropic/claude-fable-5-2 · thinking xhigh\n  CAD and 3D work\n  slow, use only for geometry"),
        format!("catalogue for the boss (one entry per model, note lines indented):\n{menu}"),
    );

    // A resumed worker comes back on the model it ran, not on a changed worker default.
    std::fs::write(
        paths.settings(),
        json!({ "telemetry": { "keep": false }, "worker": { "model": "anthropic/claude-opus-5-5", "thinking": "medium" },
            "overrides": { "w1": { "model": "x/old", "thinking": "low" } }, "applyToRunning": true })
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(paths.agent("w1")).unwrap();
    std::fs::write(
        paths.status("w1"),
        json!({ "name": "w1", "role": "worker", "state": "dead", "model": "anthropic/claude-fable-5-2", "thinking": "xhigh", "pid": 0, "started": 0, "updated": 0 }).to_string(),
    )
    .unwrap();
    let back = write_run(&paths, "w1").unwrap().choice;
    ck.ok(
        back.model == "anthropic/claude-fable-5-2" && back.thinking == "xhigh",
        format!(
            "resume keeps the worker's own model, old overrides ignored ({} · {})",
            back.model, back.thinking
        ),
    );
    let raw = serde_json::to_value(load_settings(&paths)).unwrap();
    ck.ok(
        raw.get("overrides").is_none() && raw.get("applyToRunning").is_none(),
        "old keys (overrides, applyToRunning) are not loaded",
    );
    ck.finish();
}

#[test]
fn settings_api_keeps_the_catalogue() {
    // Its own env, but no process-wide changes: everything goes through `perch web`.
    let env = TestEnv::new("worker-models-api");
    std::fs::write(
        env.home.join("settings.json"),
        json!({ "telemetry": { "keep": false }, "overrides": { "a": {} }, "applyToRunning": true })
            .to_string(),
    )
    .unwrap();
    let web = env.web();
    let port = web.port().expect("perch web up");
    // TS sent an Origin header; the std client sends none (a same-origin request).
    let post = |settings: serde_json::Value| {
        http(
            port,
            "POST",
            "/api/settings",
            Some(&json!({ "settings": settings })),
        )
        .map(|(_, v)| v)
        .unwrap_or_default()
    };
    let mut ck = Checks::default();
    let s = catalogue(perch_core::store::default_settings());
    let mut models = serde_json::to_value(&s.worker_models)
        .unwrap()
        .as_array()
        .unwrap()
        .clone();
    models.push(json!({ "model": "x/y", "thinking": "", "note": "  " }));
    models.push(json!({ "model": "x/z", "thinking": "", "note": "fast & cheap  \r\nno CAD\n" }));
    let r = post(
        json!({ "telemetry": { "keep": true }, "workerModels": models, "overrides": { "a": s.worker } }),
    );
    let back = http_get(port, "/api/settings").unwrap()["settings"]["workerModels"].clone();
    ck.ok(
        r["ok"] != false
            && r.get("error").is_none()
            && back.as_array().map(Vec::len) == Some(7)
            && back[4]["note"] == "CAD and 3D work\nslow, use only for geometry"
            && back[5].get("note").is_none(),
        format!("settings API stores the catalogue (blank notes dropped): {back}"),
    );
    ck.ok(
        back[6]["note"] == "fast & cheap\nno CAD",
        "multiline note kept, trailing spaces and CR dropped",
    );
    let file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(env.home.join("settings.json")).unwrap())
            .unwrap();
    ck.ok(
        file.get("overrides").is_none() && file.get("applyToRunning").is_none(),
        "saving drops the old keys from settings.json",
    );
    ck.ok(
        file["telemetry"]["keep"] == false,
        "saving settings cannot re-enable file-only telemetry",
    );
    let err = |v: serde_json::Value| v["error"].as_str().unwrap_or("").to_string();
    ck.ok(err(post(json!({ "workerModels": [{ "model": "a/b", "thinking": "", "note": "x".repeat(1001) }] }))).contains("1000"), "a note over 1000 characters is refused");
    ck.ok(
        err(post(
            json!({ "workerModels": [{ "model": "nope", "thinking": "" }] }),
        ))
        .contains("worker models"),
        "a model without provider/ is refused",
    );
    ck.ok(
        err(post(
            json!({ "workerModels": [{ "model": "a/b", "thinking": "ultra" }] }),
        ))
        .contains("worker models"),
        "an unknown level is refused",
    );
    ck.finish();
}
