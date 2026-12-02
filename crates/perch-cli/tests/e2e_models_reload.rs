//! Regression test: boss `/reload` and `MsgKind::Settings` must refresh `~/.perch/models.json`
//! offline (`allowNetwork: false`) so async-auth native providers appear
//! immediately and removed providers drop out, without waiting for `spawn` or starting any runtime.
mod common;

use common::TestEnv;
use common::fake_model::{FakeModel, default_brain};
use perch_core::fs_util::read_json;
use perch_core::store::send_msg;
use perch_types::{ModelsFile, MsgKind};
use serde_json::json;
use std::time::Duration;

#[test]
fn boss_reload_and_settings_refresh_models() {
    let env = TestEnv::new("e2e-models-reload");
    let model = FakeModel::start(default_brain());
    model.write_pi_config(&env.pi_dir);
    env.fake_settings(json!({}));
    env.apply_to_process();
    let paths = env.paths();

    let write_models_cfg = |include_dead: bool, include_m2: bool| {
        let mut fake_models = vec![json!({
            "id": "m", "name": "fake", "input": ["text", "image"], "contextWindow": 100000, "maxTokens": 1000,
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
        })];
        if include_m2 {
            fake_models.push(json!({
                "id": "m2", "name": "fake2", "input": ["text"], "contextWindow": 100000, "maxTokens": 1000,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
            }));
        }
        let mut providers = serde_json::Map::new();
        providers.insert(
            "fake".into(),
            json!({
                "baseUrl": model.base_url(),
                "api": "openai-completions",
                "apiKey": "none",
                "compat": { "supportsStore": false, "supportsDeveloperRole": false, "supportsReasoningEffort": false, "supportsUsageInStreaming": false },
                "models": fake_models
            }),
        );
        if include_dead {
            providers.insert(
                "dead".into(),
                json!({
                    "baseUrl": model.base_url(),
                    "api": "openai-completions",
                    "apiKey": "none",
                    "models": [{
                        "id": "old-flash", "name": "Old Flash", "input": ["text"], "contextWindow": 100000, "maxTokens": 1000,
                        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
                    }]
                }),
            );
        }
        std::fs::write(
            env.pi_dir.join("models.json"),
            json!({ "providers": providers }).to_string(),
        )
        .unwrap();
    };
    write_models_cfg(true, false);

    let o = env.run(&["boss"]);
    assert!(o.status.success(), "{}", common::err(&o));
    let m0: ModelsFile = env.until("initial models.json", 60, || {
        read_json::<ModelsFile>(&paths.models())
            .filter(|m| m.models.iter().any(|x| x.id == "dead/old-flash"))
    });
    assert!(m0.models.iter().any(|x| x.id == "fake/m"));

    // Remove the dead provider and install a native extension provider whose auth lives outside
    // auth.json/models.json (same async check() path as custom native providers).
    write_models_cfg(false, false);
    let ext_dir = env.pi_dir.join("extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    let token_marker = env.root.join("async-auth.token");
    let net_marker = env.root.join("network-refresh-called");
    std::fs::write(&token_marker, "ok").unwrap();
    let ext_src = format!(
        r#"import fs from "node:fs";
export default function (pi) {{
  const models = [{{
    id: "demo-pro",
    name: "Demo Pro",
    api: "async-demo",
    provider: "async-demo",
    baseUrl: "http://127.0.0.1:1",
    reasoning: true,
    input: ["text"],
    cost: {{ input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }},
    contextWindow: 1000000,
    maxTokens: 65536,
    thinkingLevelMap: {{ minimal: null, low: "l", medium: "m", high: "h", xhigh: null, max: null }},
  }}];
  pi.registerProvider({{
    id: "async-demo",
    name: "Async Auth Test Provider",
    auth: {{
      apiKey: {{
        name: "Local token",
        async check() {{
          await new Promise((r) => setTimeout(r, 40));
          return fs.existsSync({token:?}) ? {{ type: "api_key", source: "local token" }} : undefined;
        }},
        async resolve() {{
          return fs.existsSync({token:?}) ? {{ auth: {{ apiKey: "local" }}, source: "local token" }} : undefined;
        }},
      }},
    }},
    getModels: () => models,
    async refreshModels(ctx) {{
      if (ctx.allowNetwork) fs.writeFileSync({net:?}, "called");
    }},
  }});
}}
"#,
        token = token_marker.to_string_lossy(),
        net = net_marker.to_string_lossy(),
    );
    std::fs::write(ext_dir.join("async-auth-provider.ts"), ext_src).unwrap();

    std::thread::sleep(Duration::from_secs(2));
    env.tmux(&["send-keys", "-t", "=boss:", "-l", "/reload"]);
    env.tmux(&["send-keys", "-t", "=boss:", "Enter"]);

    // Right after /reload (with no spawn call), models.json must include async-demo/demo-pro
    // and drop dead/old-flash, without invoking any network refresh.
    let m1: ModelsFile = env.until("models.json updated after /reload", 60, || {
        read_json::<ModelsFile>(&paths.models()).filter(|m| m.updated > m0.updated)
    });
    let ids1: Vec<&str> = m1.models.iter().map(|m| m.id.as_str()).collect();
    assert!(
        ids1.contains(&"async-demo/demo-pro"),
        "missing async-auth provider after /reload: {ids1:?}"
    );
    assert!(
        !ids1.contains(&"dead/old-flash"),
        "dead provider lingered after /reload: {ids1:?}"
    );
    assert!(
        !net_marker.exists(),
        "offline refresh must never trigger allowNetwork provider discovery"
    );

    // Saving settings (MsgKind::Settings) also refreshes models.json from pi's live config.
    write_models_cfg(false, true);
    send_msg(&paths, "boss", common::msg("user", MsgKind::Settings, "")).unwrap();
    let m2: ModelsFile = env.until("models.json updated after Settings message", 60, || {
        read_json::<ModelsFile>(&paths.models())
            .filter(|m| m.models.iter().any(|x| x.id == "fake/m2"))
    });
    assert!(m2.models.iter().any(|x| x.id == "async-demo/demo-pro"));
    assert!(!m2.models.iter().any(|x| x.id == "dead/old-flash"));
    assert!(!net_marker.exists());
}
