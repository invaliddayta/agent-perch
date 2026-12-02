//! Settings (`settings.tsx`): app updates, boss & worker models, recovery. (The view a device
//! opens on is the one last used, and the terminal has its own text-size buttons: no settings
//! for either. The user's name stays in settings.json.) Each section is a quiet heading over one box of rows (label left,
//! control right); the worker models are a list whose rows open a sheet, like the rest of the app.

use crate::{App, with};
use perch_ui::fmt::{short_model, split_version, upd_state};
use perch_ui::json::{Value, json, json_struct};
use perch_ui::logic::term_href;
use perch_ui::types::{Recovery, Snapshot};
use perch_ui::voice_draft::{VoiceDraft, can_send};
use perch_ui::web::dom::{El, VNode, h, request_render, text, when};
use perch_ui::web::ui::{chev, dot, icon, sheet};
use perch_ui::web::util::*;
use perch_ui::web::voice::{new_draft, voice_button, voice_status};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{JsFuture, spawn_local};

const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Model {
        pub id: String,
        pub provider: String,
        pub name: String,
        pub thinking: Option<Vec<String>>,
    }
}

#[derive(Default)]
struct Recover {
    model: String,
    draft: Option<VoiceDraft>,
    busy: bool,
    error: String,
    launched: Option<Recovery>,
    init: bool,
}

pub struct State {
    loaded: Option<Value>,
    models: Vec<Model>,
    draft: Option<Value>,
    msg: String,
    saving: bool,
    rec: Recover,
    app_info: Value,
    latest: Option<(f64, String)>,
    app_busy: Option<(f64, String)>,
    app_timer: i32,
    /// The worker model whose sheet is open (its index in the draft's `workerModels`).
    edit: Option<usize>,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> State {
        State {
            loaded: None,
            models: vec![],
            draft: None,
            msg: String::new(),
            saving: false,
            rec: Recover::default(),
            app_info: Value::Null,
            latest: None,
            app_busy: None,
            app_timer: 0,
            edit: None,
        }
    }
}

async fn load() {
    let r = api("/api/settings", None).await;
    with(|a| {
        let st = &mut a.settings;
        if let Some(e) = error_of(&r) {
            st.msg = e;
            return;
        }
        st.models =
            perch_ui::json::FromJson::from_json(r.get("models").cloned().unwrap_or_default())
                .unwrap_or_default();
        st.draft = r.get("settings").cloned();
        st.loaded = Some(r);
    });
    request_render();
}

fn read_app() {
    if let Some(v) = app_call("version", &[])
        .and_then(|v| v.as_string())
        .and_then(|s| perch_ui::json::parse(&s).ok())
    {
        with(|a| {
            let st = &mut a.settings;
            // A check is over when the app's text changes, or after a minute.
            let upd = v
                .get("update")
                .and_then(|u| u.as_str())
                .unwrap_or_default()
                .to_string();
            if let Some((at, u)) = &st.app_busy
                && (*u != upd || date_now() - at > 60_000.0)
            {
                st.app_busy = None;
            }
            st.app_info = v;
        });
        request_render();
    }
}

fn fetch_latest() {
    spawn_local(async {
        let init = web_sys::RequestInit::new();
        init.set_cache(web_sys::RequestCache::NoStore);
        let p = win().fetch_with_str_and_init("/app/version", &init);
        let v = async {
            let r: web_sys::Response = JsFuture::from(p).await.ok()?.unchecked_into();
            if !r.ok() {
                return None;
            }
            let t = JsFuture::from(r.text().ok()?).await.ok()?;
            perch_ui::json::parse(&t.as_string()?).ok()
        };
        let Some(v) = v.await else { return };
        let code = v.get("versionCode").and_then(|c| c.as_f64()).unwrap_or(0.0);
        let name = v
            .get("versionName")
            .and_then(|c| c.as_str())
            .unwrap_or_default()
            .to_string();
        with(|a| a.settings.latest = Some((code, name)));
        request_render();
    });
}

/// The route opened Settings: load, and inside the app poll its version once a second.
pub fn open() {
    with(|a| {
        a.settings.loaded = None;
        a.settings.draft = None;
        a.settings.msg.clear();
        a.settings.edit = None;
    });
    spawn_local(load());
    if app_has("version") {
        read_app();
        fetch_latest();
        let id = perch_ui::web::app::interval(1000, read_app);
        with(|a| a.settings.app_timer = id);
    }
}

pub fn close() {
    let id = with(|a| {
        if let Some(d) = a.settings.rec.draft.take() {
            d.dispose();
        }
        std::mem::take(&mut a.settings.app_timer)
    });
    if id != 0 {
        win().clear_interval_with_handle(id);
    }
}

fn thinking_of<'a>(models: &'a [Model], model: &str) -> Vec<&'a str> {
    match models
        .iter()
        .find(|m| m.id == model)
        .and_then(|m| m.thinking.as_ref())
    {
        Some(t) => t.iter().map(|s| s.as_str()).collect(),
        None => LEVELS.to_vec(),
    }
}

/// Pick a model; keep the thinking level if the new model has it, else its highest.
fn with_model(models: &[Model], c: &Value, model: &str) -> Value {
    let ok = thinking_of(models, model);
    let cur = c
        .get("thinking")
        .and_then(|t| t.as_str())
        .unwrap_or_default();
    let thinking = if cur.is_empty() || ok.contains(&cur) {
        cur.to_string()
    } else {
        ok.last().map(|s| s.to_string()).unwrap_or_default()
    };
    let mut out = c.clone();
    if !out.is_object() {
        out = json!({});
    }
    out["model"] = json!(model);
    out["thinking"] = json!(thinking);
    out
}

fn sv<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(|x| x.as_str()).unwrap_or_default()
}

fn model_select(
    models: &[Model],
    value: &str,
    required: bool,
    label: Option<&str>,
    on_change: impl Fn(String) + 'static,
) -> El {
    let known = models.iter().any(|m| m.id == value);
    let mut groups: Vec<(&str, Vec<&Model>)> = Vec::new();
    for m in models {
        match groups.iter_mut().find(|(p, _)| *p == m.provider) {
            Some((_, v)) => v.push(m),
            None => groups.push((&m.provider, vec![m])),
        }
    }
    h("select")
        .class("txt")
        .attr_if(
            label.is_some(),
            "aria-label",
            label.unwrap_or_default().to_string(),
        )
        .value(value.to_string())
        .on("change", move |e| on_change(target_value(e)))
        .child(
            h("option")
                .attr("value", "")
                .disabled(required)
                .txt(if required {
                    "Choose a model…"
                } else {
                    "pi's default"
                }),
        )
        .child(when(!known && !value.is_empty(), || {
            h("option")
                .attr("value", value.to_string())
                .txt(format!("{value} (not available)"))
                .into()
        }))
        .kids(groups.into_iter().map(|(p, ms)| {
            h("optgroup")
                .attr("label", p.to_string())
                .kids(ms.into_iter().map(|m| {
                    h("option")
                        .attr("value", m.id.clone())
                        .txt(m.id.split('/').skip(1).collect::<Vec<_>>().join("/"))
                }))
        }))
}

fn levels(
    models: &[Model],
    model: &str,
    thinking: &str,
    auto: &'static str,
    on_change: impl Fn(String) + Clone + 'static,
) -> El {
    let ok = thinking_of(models, model);
    let opts: Vec<&str> = std::iter::once("")
        .chain(LEVELS.iter().copied().filter(|l| ok.contains(l)))
        .collect();
    h("div")
        .class("seg")
        .attr("role", "radiogroup")
        .kids(opts.into_iter().map(|l| {
            let f = on_change.clone();
            let short = match l {
                "minimal" => Some("min"),
                "medium" => Some("med"),
                _ => None,
            };
            let on = thinking == l;
            h("button")
                .typ("button")
                .attr("role", "radio")
                .attr("aria-checked", on.to_string())
                .class(if on { "on" } else { "" })
                .click(move |_| f(l.to_string()))
                .title(if !l.is_empty() {
                    l
                } else if auto == "auto" {
                    "pi's default"
                } else {
                    auto
                })
                .kids(match short {
                    Some(s) => vec![
                        VNode::from(h("span").class("full").txt(l)),
                        h("span").class("short").txt(s).into(),
                    ],
                    None => vec![text(if l.is_empty() { auto } else { l })],
                })
        }))
}

/// Edit the settings draft.
fn set(f: impl FnOnce(&mut Value, &[Model])) {
    with(|a| {
        let models = a.settings.models.clone();
        if let Some(d) = a.settings.draft.as_mut() {
            f(d, &models);
        }
        a.settings.msg.clear();
    });
    request_render();
}

/// A settings row: label left, control right. `stack` puts a wide control (the thinking
/// levels) below its label on a phone.
fn row(label: &str, stack: bool, control: impl Into<VNode>) -> El {
    h("div")
        .class(if stack { "setrow stack" } else { "setrow" })
        .child(h("label").txt(label))
        .child(control)
}

/// A model id without its provider ("anthropic/claude-x" -> "claude-x").
fn model_name(id: &str) -> String {
    match id.split_once('/') {
        Some((_, name)) if !name.is_empty() => name.to_string(),
        _ => id.to_string(),
    }
}

fn close_model() {
    with(|a| a.settings.edit = None);
    request_render();
}

/// One worker model, opened from its row: which model, how hard it thinks, when the boss
/// should pick it. Edits go to the draft like every other setting.
fn model_sheet(models: &[Model], wmodels: &[Value], worker_model: &str, i: usize) -> VNode {
    let Some(m) = wmodels.get(i) else {
        return VNode::Empty;
    };
    let model = sv(m, "model").to_string();
    let note = sv(m, "note").to_string();
    let lines = note.split('\n').count().clamp(3, 8);
    sheet(
        "model-sheet",
        "Worker model".into(),
        close_model,
        vec![
            h("h2").txt(if model.is_empty() {
                "New model".to_string()
            } else {
                model_name(&model)
            })
                .into(),
            when(!model.is_empty() && model == worker_model, || {
                h("span").class("mbadge").txt("default").into()
            }),
        ],
        |el| {
            el.child(
                h("div")
                    .class("sdet")
                    .child(
                        h("div")
                            .class("sdet-row")
                            .child(h("div").class("sdet-k").txt("Model"))
                            .child(model_select(models, &model, false, Some("Model"), move |v| {
                                set(|d, ms| {
                                    let cur = d["workerModels"][i].clone();
                                    let mut n = with_model(ms, &cur, &v);
                                    if let Some(note) = cur.get("note") {
                                        n["note"] = note.clone();
                                    }
                                    d["workerModels"][i] = n;
                                })
                            })),
                    )
                    .child(
                        h("div")
                            .class("sdet-row")
                            .child(h("div").class("sdet-k").txt("Thinking"))
                            .child(levels(models, &model, sv(m, "thinking"), "default", move |l| {
                                set(move |d, _| d["workerModels"][i]["thinking"] = json!(l))
                            })),
                    )
                    .child(
                        h("div")
                            .class("sdet-row")
                            .child(h("div").class("sdet-k").txt("When to pick it"))
                            .child(
                                h("textarea")
                                    .class("txt mnote")
                                    .attr("aria-label", format!("What {model} is for"))
                                    .attr("placeholder", "Tell the boss what this model is good for…")
                                    .attr("rows", lines.to_string())
                                    .attr("maxlength", "1000")
                                    .value(note)
                                    .on("input", move |e| {
                                        let v = target_value(e);
                                        set(|d, _| d["workerModels"][i]["note"] = json!(v));
                                    }),
                            ),
                    ),
            )
            .child(
                h("div")
                    .class("acts")
                    .child(h("button").typ("button").class("btn").click(|_| close_model()).txt("Done"))
                    .child(
                        h("button")
                            .typ("button")
                            .class("btn ghost danger")
                            .attr("aria-label", format!("Remove {model}"))
                            .click(move |_| {
                                with(|a| a.settings.edit = None);
                                set(|d, _| {
                                    if let Some(a) = d["workerModels"].as_array_mut()
                                        && i < a.len()
                                    {
                                        a.remove(i);
                                    }
                                })
                            })
                            .txt("Remove"),
                    ),
            )
        },
    )
}

fn session_recovery(a: &mut App, s: &Snapshot, models: &[Model], default_model: &str) -> VNode {
    let st = &mut a.settings.rec;
    if !st.init {
        st.init = true;
        let saved = ls_get("np-recovery-model").unwrap_or_default();
        st.model = models
            .iter()
            .find(|m| m.id == saved)
            .or_else(|| models.iter().find(|m| m.id == default_model))
            .or(models.first())
            .map(|m| m.id.clone())
            .unwrap_or_default();
    }
    let draft = st
        .draft
        .get_or_insert_with(|| new_draft(String::new(), vec![]))
        .clone();
    let dstate = draft.state();
    let recent: Option<Recovery> = s
        .recoveries
        .iter()
        .flatten()
        .find(|r| r.target == "boss")
        .cloned()
        .or_else(|| st.launched.clone());
    let helper = recent
        .as_ref()
        .and_then(|r| s.workers.iter().find(|w| w.name == r.worker));
    let helper_session = helper.and_then(|h| h.tmux.clone()).or_else(|| {
        recent
            .as_ref()
            .and_then(|r| s.unmanaged.iter().find(|t| t.name == r.worker))
            .map(|t| t.name.clone())
    });
    let active = recent.as_ref().is_some_and(|r| r.active);
    let busy = st.busy || dstate.busy;
    let can = !busy
        && !active
        && models.iter().any(|m| m.id == st.model)
        && s.boss.is_some()
        && can_send(&dstate, true);
    let draft_send = draft.clone();
    let recover = move || {
        let (model, draft) = with(|a| {
            let r = &mut a.settings.rec;
            r.busy = true;
            r.error.clear();
            (r.model.clone(), draft_send.clone())
        });
        spawn_local(async move {
            let m = model.clone();
            let res = draft
                .send(
                    Box::new(move |info, _ids| {
                        let m = m.clone();
                        Box::pin(async move {
                            let r = api(
                                "/api/recover",
                                Some(json!({ "target": "boss", "model": m, "info": info })),
                            )
                            .await;
                            if let Some(e) = error_of(&r) {
                                return Err(e);
                            }
                            ls_set("np-recovery-model", &m);
                            with(|a| {
                                a.settings.rec.launched = r
                                    .get("recovery")
                                    .cloned()
                                    .and_then(|v| perch_ui::json::FromJson::from_json(v).ok());
                            });
                            Ok(())
                        })
                    }),
                    true,
                )
                .await;
            with(|a| {
                let rec = &mut a.settings.rec;
                rec.busy = false;
                if let Err(e) = res {
                    rec.error = e;
                }
            });
            request_render();
        });
    };
    let d_in = draft.clone();
    let secure = s.secure_url.as_deref();
    h("section")
        .class("set recovery")
        .child(h("h2").child(dot("error", false)).txt(" Recover"))
        .child(
            h("p")
                .class("rec-desc")
                .txt("If the boss session stalls, try recovering it with another agent."),
        )
        .child(
            h("div")
                .class("rec-model")
                .child(h("label").txt("Model"))
                .child(model_select(
                    models,
                    &st.model,
                    true,
                    Some("Recovery model"),
                    move |v| {
                        with(|a| {
                            a.settings.rec.model = v;
                            a.settings.rec.error.clear();
                        })
                    },
                )),
        )
        .child(voice_status(&draft, &dstate, secure))
        .child(
            h("textarea")
                .id("recovery-info")
                .class("txt")
                .attr("rows", "2")
                .attr("maxlength", "8000")
                .readonly(busy)
                .value(dstate.text.clone())
                .attr("placeholder", "What needs recovering or what's broken…")
                .on("input", move |e| d_in.edit(target_value(e))),
        )
        .child(
            h("div")
                .class("rec-acts")
                .child(
                    h("button")
                        .typ("button")
                        .class("btn rec-btn")
                        .disabled(!can)
                        .click(move |_| {
                            if with(|a| a.settings.rec.busy) {
                                return;
                            }
                            recover()
                        })
                        .txt(if busy {
                            "Launching recovery…"
                        } else if active {
                            "Recovery running"
                        } else {
                            "Recover session"
                        }),
                )
                .child(voice_button(&draft, &dstate, busy)),
        )
        .child(
            h("div")
                .attr("aria-live", "polite")
                .child(when(!st.error.is_empty(), || {
                    h("p").class("err").txt(st.error.clone()).into()
                }))
                .child(match &recent {
                    Some(r) => h("div")
                        .class("recovery-result")
                        .child(
                            h("p")
                                .child(h("b").txt(r.worker.clone()))
                                .txt(format!(
                                    " · {}{}",
                                    r.state,
                                    helper
                                        .filter(|h| !h.headline.is_empty())
                                        .map(|h| format!(" — {}", h.headline))
                                        .unwrap_or_default()
                                )),
                        )
                        .child(match &r.error {
                            Some(e) if !e.is_empty() => h("p").class("err").txt(e.clone()).into(),
                            _ => VNode::Empty,
                        })
                        .child(match &helper_session {
                            Some(t) => h("a")
                                .class("btn sm")
                                .href(term_href(t))
                                .txt("Open recovery agent")
                                .into(),
                            None => VNode::Empty,
                        })
                        .child(
                            h("p")
                                .class("faint small")
                                .txt("Backup: ")
                                .child(h("span").class("mono").txt(r.backup.clone())),
                        )
                        .into(),
                    None => VNode::Empty,
                }),
        )
        .into()
}

/// Version and updates, only inside the Android app.
fn app_section(a: &App) -> VNode {
    let has_app = perch_app().is_some();
    let wv = win()
        .navigator()
        .user_agent()
        .unwrap_or_default()
        .contains("; wv)");
    if !has_app && !wv {
        return VNode::Empty;
    }
    if !app_has("version") {
        return h("section")
            .class("set")
            .child(h("h2").txt("App"))
            .child(
                h("p")
                    .class("faint small")
                    .txt("Update in the app's own settings (long-press the icon)."),
            )
            .into();
    }
    let st = &a.settings;
    let update = sv(&st.app_info, "update").to_string();
    let code = st
        .app_info
        .get("code")
        .and_then(|c| c.as_f64())
        .unwrap_or(0.0);
    let u = upd_state(
        &update,
        code,
        st.latest.as_ref().map(|(c, n)| (*c, n.as_str())),
        st.app_busy.is_some(),
    );
    let (ver, hash) = split_version(sv(&st.app_info, "name"));
    let color = match u.kind {
        "ok" => "var(--s-working)",
        "busy" => "var(--s-asking)",
        "new" => "var(--accent)",
        "warn" => "var(--s-needs)",
        _ => "var(--s-error)",
    };
    h("section")
        .class("set")
        .child(h("h2").txt("App"))
        .child(
            h("div")
                .class(format!("upd is-{}", u.kind))
                .style(format!("--c: {color}"))
                .child(
                    h("div")
                        .class("upd-ver")
                        .child(
                            h("b")
                                .txt(format!("perch {}", if ver.is_empty() { "?" } else { &ver })),
                        )
                        .child(when(!hash.is_empty(), || {
                            h("span").class("mono faint").txt(hash.clone()).into()
                        })),
                )
                .child(
                    h("div")
                        .class("upd-row")
                        .child(h("span").class(format!(
                            "dot {}",
                            if u.kind == "busy" { "pulse" } else { "" }
                        )))
                        .child(h("span").class("upd-title").txt(u.title.clone()))
                        .child(match u.act {
                            Some(act) => h("button")
                                .typ("button")
                                .class(format!(
                                    "btn sm {}",
                                    if u.kind == "new" { "go" } else { "" }
                                ))
                                .click(move |_| {
                                    with(|a| {
                                        a.settings.app_busy = Some((date_now(), update.clone()))
                                    });
                                    app_call("checkUpdates", &[]);
                                    fetch_latest();
                                })
                                .txt(act)
                                .into(),
                            None => VNode::Empty,
                        }),
                )
                .child(match &u.sub {
                    Some(s) => h("p").class("upd-sub").txt(s.clone()).into(),
                    None => VNode::Empty,
                }),
        )
        .into()
}

pub fn view(a: &mut App, s: &Snapshot) -> VNode {
    let (Some(data), Some(draft)) = (a.settings.loaded.clone(), a.settings.draft.clone()) else {
        let msg = a.settings.msg.clone();
        return h("div")
            .class("view settings")
            .child(h("header").class("vh").child(h("h1").txt("Settings")))
            .child(h("div").class("pad faint").txt(if msg.is_empty() {
                "loading models from pi…".to_string()
            } else {
                msg
            }))
            .into();
    };
    let models = a.settings.models.clone();
    let saved = data.get("settings").cloned().unwrap_or_default();
    let dirty = draft != saved;
    let msg = a.settings.msg.clone();
    let saving = a.settings.saving;
    let boss = draft.get("boss").cloned().unwrap_or_default();
    let worker = draft.get("worker").cloned().unwrap_or_default();
    let wmodels: Vec<Value> = draft
        .get("workerModels")
        .and_then(|w| w.as_array())
        .cloned()
        .unwrap_or_default();
    let edit = a.settings.edit;
    let save = || {
        let d = with(|a| {
            a.settings.saving = true;
            a.settings.draft.clone()
        });
        spawn_local(async move {
            let r = api("/api/settings", Some(json!({ "settings": d }))).await;
            with(|a| a.settings.saving = false);
            request_render();
            if let Some(e) = error_of(&r) {
                with(|a| a.settings.msg = e);
                return;
            }
            with(|a| a.settings.msg = "Saved.".into());
            load().await;
        });
    };
    let default_worker = sv(&saved.get("worker").cloned().unwrap_or_default(), "model").to_string();
    let recovery = session_recovery(a, s, &models, &default_worker);
    let worker_model = sv(&worker, "model").to_string();
    h("div")
        .class("view settings")
        .child(h("header").class("vh").child(h("h1").txt("Settings")))
        .child(
            h("div")
                .class("pad narrow")
                .child(app_section(a))
                .child(
                    h("section")
                        .class("set")
                        .child(h("h2").txt("Boss"))
                        .child(
                            h("div")
                                .class("group")
                                .child(row(
                                    "Model",
                                    false,
                                    model_select(&models, sv(&boss, "model"), false, Some("Boss model"), move |v| {
                                        set(|d, ms| d["boss"] = with_model(ms, &d["boss"], &v));
                                    }),
                                ))
                                .child(row(
                                    "Thinking",
                                    true,
                                    levels(&models, sv(&boss, "model"), sv(&boss, "thinking"), "auto", |l| {
                                        set(move |d, _| d["boss"]["thinking"] = json!(l))
                                    }),
                                )),
                        )
                        .child(match &s.boss {
                            Some(b) => h("p")
                                .class("gnote")
                                .txt(format!(
                                    "Running now: {} · {}",
                                    short_model(b.model.as_deref()),
                                    b.thinking
                                        .clone()
                                        .filter(|t| !t.is_empty())
                                        .unwrap_or_else(|| "auto".into())
                                ))
                                .into(),
                            None => VNode::Empty,
                        }),
                )
                .child(
                    h("section")
                        .class("set")
                        .child(h("h2").txt("Workers"))
                        .child(
                            h("div")
                                .class("group")
                                .child(row(
                                    "Default model",
                                    false,
                                    model_select(&models, sv(&worker, "model"), false, Some("Default worker model"), |v| {
                                        set(|d, ms| d["worker"] = with_model(ms, &d["worker"], &v))
                                    }),
                                ))
                                .child(row(
                                    "Thinking",
                                    true,
                                    levels(&models, sv(&worker, "model"), sv(&worker, "thinking"), "auto", |l| {
                                        set(move |d, _| d["worker"]["thinking"] = json!(l))
                                    }),
                                )),
                        ),
                )
                .child(
                    h("section")
                        .class("set")
                        .child(h("h2").txt("Worker models"))
                        .child(
                            h("div")
                                .class("list models")
                                .kids(wmodels.iter().enumerate().map(|(i, m)| {
                                    let model = sv(m, "model").to_string();
                                    let note = sv(m, "note").lines().next().unwrap_or_default().to_string();
                                    let thinking = sv(m, "thinking");
                                    h("button")
                                        .typ("button")
                                        .class("mrow")
                                        .click(move |_| {
                                            with(|a| a.settings.edit = Some(i));
                                            request_render();
                                        })
                                        .child(
                                            h("span")
                                                .class("mmain")
                                                .child(
                                                    h("span")
                                                        .class("mname")
                                                        .child(h("b").txt(if model.is_empty() {
                                                            "Choose a model…".to_string()
                                                        } else {
                                                            model_name(&model)
                                                        }))
                                                        .child(when(!model.is_empty() && model == worker_model, || {
                                                            h("span").class("mbadge").txt("default").into()
                                                        })),
                                                )
                                                .child(
                                                    h("span")
                                                        .class(if note.is_empty() { "mwhen none" } else { "mwhen" })
                                                        .txt(if note.is_empty() {
                                                            "No note on when to pick it".to_string()
                                                        } else {
                                                            note
                                                        }),
                                                ),
                                        )
                                        .child(h("span").class("mlvl mono").txt(if thinking.is_empty() {
                                            "default"
                                        } else {
                                            thinking
                                        }))
                                        .child(chev())
                                }))
                                .child(
                                    h("button")
                                        .typ("button")
                                        .class("mrow add")
                                        .click(|_| {
                                            set(|d, ms| {
                                                let used: Vec<String> = d["workerModels"]
                                                    .as_array()
                                                    .map(|a| a.iter().map(|w| sv(w, "model").to_string()).collect())
                                                    .unwrap_or_default();
                                                let pick = ms
                                                    .iter()
                                                    .find(|x| !used.contains(&x.id))
                                                    .map(|x| x.id.clone())
                                                    .unwrap_or_default();
                                                if !d["workerModels"].is_array() {
                                                    d["workerModels"] = json!([]);
                                                }
                                                if let Some(a) = d["workerModels"].as_array_mut() {
                                                    a.push(json!({ "model": pick, "thinking": "" }));
                                                }
                                            });
                                            // The new model opens right away.
                                            with(|a| {
                                                a.settings.edit = a
                                                    .settings
                                                    .draft
                                                    .as_ref()
                                                    .and_then(|d| d["workerModels"].as_array())
                                                    .map(|a| a.len().saturating_sub(1));
                                            });
                                        })
                                        .child(icon("plus", 14))
                                        .txt("Add model"),
                                ),
                        )
                        .child(
                            h("p")
                                .class("gnote")
                                .txt("The boss picks from these for each worker. A note tells it when a model fits."),
                        ),
                )
                .child(recovery),
        )
        .child(when(dirty || !msg.is_empty(), || {
            h("div")
                .class(format!("savebar {}", if dirty { "" } else { "ok" }))
                .child(h("span").txt(if dirty {
                    "Unsaved changes".to_string()
                } else {
                    msg.clone()
                }))
                .child(when(dirty, || {
                    h("span")
                        .attr("style", "display: contents")
                        .child(
                            h("button")
                                .class("btn ghost")
                                .click(|_| {
                                    with(|a| {
                                        a.settings.draft = a
                                            .settings
                                            .loaded
                                            .as_ref()
                                            .and_then(|l| l.get("settings").cloned())
                                    })
                                })
                                .txt("Discard"),
                        )
                        .child(
                            h("button")
                                .class("btn go")
                                .disabled(saving)
                                .click(move |_| save())
                                .child(icon("enter", 14))
                                .txt(if saving { " Saving…" } else { " Save" }),
                        )
                        .into()
                }))
                .child(when(!dirty && !msg.is_empty(), || {
                    h("button")
                        .class("iconbtn")
                        .click(|_| with(|a| a.settings.msg.clear()))
                        .attr("aria-label", "Dismiss")
                        .child(icon("x", 16))
                        .into()
                }))
                .into()
        }))
        .child(match edit {
            Some(i) => model_sheet(&models, &wmodels, &worker_model, i),
            None => VNode::Empty,
        })
        .into()
}
