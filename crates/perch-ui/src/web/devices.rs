//! Machines (`devices.tsx`): the terminal session list, and one card per device and shared
//! resource on the overview. A device is one row (state, CPU / GPU / RAM); a tap opens its
//! sheet. A device's state (also "unreachable") shows only there.

use super::app::{App, now, with};
use super::dom::{El, VNode, h, request_render, when};
use super::ui::{chev, dot, icon, meter, sheet};
use super::util::clock;
use crate::fmt::{ago, dur, fixed, gb, js_round, lvl, num, tb, uptime};
use crate::json::Value;
use crate::logic::{Shown, background_text, color, live_workers, shown, sorted_workers, term_href};
use crate::types::{Bat, Device, DeviceHealth, Resource, Snapshot};

/// The device whose sheet is open.
#[derive(Default)]
pub struct State {
    pub selected: Option<String>,
}

pub fn close() {
    with(|a| a.overview.devices.selected = None);
    request_render();
}

fn open(name: String) {
    with(|a| a.overview.devices.selected = Some(name));
    request_render();
}

/// Every tmux session that has a terminal: boss and active workers. A worker with
/// background work shows it ("job mk2-route · 1h07m") instead of its age.
pub fn session_list(
    s: &Snapshot,
    active: Option<&str>,
    on_pick: Option<std::rc::Rc<dyn Fn()>>,
) -> VNode {
    let row = |name: &str, st: &str, sub: String, title: Option<String>| -> El {
        let pick = on_pick.clone();
        h("a")
            .key(name.to_string())
            .class(format!(
                "srow {}",
                if active == Some(name) { "on" } else { "" }
            ))
            .href(term_href(name))
            .attr_if(title.is_some(), "title", title.unwrap_or_default())
            .on_quiet("click", move |_| {
                if let Some(p) = &pick {
                    p();
                }
            })
            .child(dot(st, st == "needs"))
            .child(h("span").class("nm").txt(name))
            .child(h("span").class("sub mono").txt(sub))
    };
    let mut el = h("div").class("slist");
    if s.boss_tmux {
        el = el.child(row(
            "boss",
            s.boss.as_ref().map(|b| b.state.as_str()).unwrap_or("idle"),
            "boss".into(),
            None,
        ));
    }
    for w in sorted_workers(s)
        .into_iter()
        .filter(|w| w.state != "stopped")
    {
        let Some(t) = &w.tmux else { continue };
        let st = shown(s, w);
        let bg = background_text(s, w);
        let sub = if bg.is_empty() || st == Shown::Needs { ago(w.updated, now()) } else { bg };
        el = el.child(row(t, st.key(), sub, Some(w.headline.clone())));
    }
    el.into()
}

// ---------------------------------------------------------------- devices.tsx

/// The state colour of a device's dot.
pub fn state_dot(state: &str) -> &'static str {
    match state {
        "on" => "working",
        "off" => "stopped",
        "unreachable" => "offline",
        _ => "error",
    }
}

/// One reading in the device sheet: label, meter, value. Green until `level` says "warn" or
/// "crit"; no colour per kind of reading. What else there is to say goes in the tooltip.
fn bar(k: &str, pct: f64, v: String, level: &str, title: String) -> VNode {
    h("div")
        .class(format!("dbar {level}"))
        .attr_if(!title.is_empty(), "title", title.clone())
        .child(h("span").class("k").txt(k))
        .child(meter(pct))
        .child(h("span").class("v").txt(v))
        .into()
}

/// A laptop's battery as a reading: "82%", with what it is doing in the tooltip.
fn battery(b: &Bat) -> VNode {
    let charging = b.status == "charging";
    let ac = b.ac.unwrap_or(false);
    let level = if charging || ac {
        ""
    } else if b.pct <= 10.0 {
        "crit"
    } else if b.pct <= 25.0 {
        "warn"
    } else {
        ""
    };
    let mut what = if charging {
        "charging".to_string()
    } else if b.status == "full" {
        "full".into()
    } else if b.status == "discharging" {
        "on battery".into()
    } else if ac {
        "plugged in".into()
    } else {
        b.status.clone()
    };
    if let Some(w) = b.watts.filter(|w| *w != 0.0) {
        what += &format!(", {} W", num(w));
    }
    match b.mins {
        Some(m) if charging => what += &format!(", {} to full", dur(m)),
        Some(m) if b.status == "discharging" => what += &format!(", {} left", dur(m)),
        _ => {}
    }
    bar("Battery", b.pct, format!("{}%", num(b.pct)), level, what)
}

/// An hour of one series as a line, scaled to its own maximum (or a fixed one).
fn trend(pts: &[Vec<Option<f64>>], i: usize, max: Option<f64>, label: &str, unit: &str) -> VNode {
    let c = "currentColor";
    let at = |p: &Vec<Option<f64>>, i: usize| p.get(i).copied().flatten();
    let vals: Vec<f64> = pts.iter().filter_map(|p| at(p, i)).collect();
    if vals.len() < 2 {
        return VNode::Empty;
    }
    let (w, hh) = (120.0, 26.0);
    let t0 = at(&pts[0], 0).unwrap_or(0.0);
    let span = (at(&pts[pts.len() - 1], 0).unwrap_or(0.0) - t0).max(1.0);
    let peak = vals.iter().cloned().fold(f64::MIN, f64::max);
    let m = max.unwrap_or(peak.max(1.0));
    let xy: Vec<String> = pts
        .iter()
        .filter_map(|p| Some((at(p, 0)?, at(p, i)?)))
        .map(|(t, v)| {
            format!(
                "{},{}",
                fixed((t - t0) / span * w, 1),
                fixed(hh - 2.0 - v / m * (hh - 4.0), 1)
            )
        })
        .collect();
    let avg = vals.iter().sum::<f64>() / vals.len() as f64;
    let xs = xy.join(" ");
    h("div")
        .class("trend")
        .title(format!(
            "{label}, last {} min: average {}{unit}, peak {}{unit}",
            num(js_round(span / 60000.0)),
            num(js_round(avg)),
            num(js_round(peak))
        ))
        .child(h("span").class("k").txt(label))
        .child(
            h("svg")
                .attr("width", "100%")
                .attr("height", num(hh))
                .attr("viewBox", format!("0 0 {} {}", num(w), num(hh)))
                .attr("preserveAspectRatio", "none")
                .attr("aria-hidden", "true")
                .child(
                    h("polyline")
                        .attr(
                            "points",
                            format!("0,{} {xs} {},{}", num(hh), num(w), num(hh)),
                        )
                        .attr("fill", c)
                        .attr("fill-opacity", "0.12")
                        .attr("stroke", "none"),
                )
                .child(
                    h("polyline")
                        .attr("points", xs.clone())
                        .attr("fill", "none")
                        .attr("stroke", c)
                        .attr("stroke-width", "1.5")
                        .attr("stroke-linejoin", "round")
                        .attr("vector-effect", "non-scaling-stroke"),
                ),
        )
        .into()
}

/// A health problem of the device, in words. A healthy device, or one whose last check is
/// old, says nothing: the sheet shows what needs a look, not that all is well.
fn health_problem(dh: &DeviceHealth) -> VNode {
    let stale = dh.at > 0.0 && now() - dh.at > 2_700_000.0;
    let (dot_kind, cls) = match dh.status.as_str() {
        "crit" if !stale => ("dead", "crit"),
        "warn" if !stale => ("needs", "warn"),
        _ => return VNode::Empty,
    };
    // The checks that are not ok; all of them in the tooltip.
    let bad: Vec<String> = dh.checks.iter().filter(|c| matches!(c.status.as_str(), "warn" | "crit")).map(|c| c.summary.clone()).filter(|t| !t.is_empty()).collect();
    let tip = dh
        .checks
        .iter()
        .map(|c| match c.detail.as_deref().filter(|d| !d.is_empty() && *d != c.summary.as_str()) {
            Some(d) => format!("[{}] {}: {} ({})", c.status, c.id, c.summary, d),
            None => format!("[{}] {}: {}", c.status, c.id, c.summary),
        })
        .collect::<Vec<_>>()
        .join("\n");
    h("div")
        .class(format!("dhealth {cls}"))
        .title(tip)
        .child(dot(dot_kind, false))
        .child(h("span").class("dhv").txt(if bad.is_empty() { dh.summary.clone() } else { bad.join(" · ") }))
        .into()
}

/// A reading on a closed card: label and percentage over a mini meter (the subscription
/// cards' reading).
fn metric(k: &str, pct: f64, level: &str) -> VNode {
    h("span")
        .class(format!("dmet {level}"))
        .child(
            h("span")
                .class("dmet-top")
                .child(h("span").class("k").txt(k))
                .child(h("span").class("v mono").txt(format!("{}%", num(js_round(pct))))),
        )
        .child(meter(pct))
        .into()
}

/// A device's icon with its state as a small dot on it: unlike a worker's dot and stripe.
fn device_icon(d: &Device, size: u32) -> VNode {
    let laptop = d.hw.as_ref().is_some_and(|h| h.bat.is_some());
    h("span")
        .class("dico")
        .child(icon(if laptop { "laptop" } else { "server" }, size))
        .child(dot(state_dot(&d.state), false))
        .into()
}

/// "unreachable 12m": the state of a device that is not on, with how long.
fn off_text(d: &Device) -> String {
    match d.since.filter(|t| *t > 0.0) {
        Some(t) => format!("{} {}", d.state, ago(t, now())),
        None => d.state.clone(),
    }
}

fn watts_text(d: &Device) -> Option<String> {
    d.watts
        .filter(|_| d.state == "on")
        .map(|w| format!("{} W", num(js_round(w))))
}

/// Readings older than this are shown dimmed.
fn stale(d: &Device) -> bool {
    d.state != "on" || d.hw.as_ref().is_none_or(|hw| now() - hw.at > 90_000.0)
}

/// One row per device: icon with its state dot, name, then CPU / GPU / RAM as numbers over
/// mini meters, or "unreachable 12m". A tap opens the device sheet.
fn device_row(d: &Device) -> VNode {
    let on = d.state == "on";
    let title: Vec<String> = [&d.target, &d.why, &d.note]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect();
    let name = d.name.clone();
    h("button")
        .typ("button")
        .key(d.name.clone())
        .attr("data-device", d.name.clone())
        .class(format!(
            "drow {} {}",
            if stale(d) { "stale" } else { "" },
            if on { "" } else { "off" }
        ))
        .title(title.join("\n"))
        .click(move |_| open(name.clone()))
        .child(device_icon(d, 16))
        .child(h("b").class("dn").txt(d.name.clone()))
        .child(watts_text(d).map(|w| VNode::from(h("span").class("dw mono").txt(w))))
        .child::<VNode>(match d.hw.as_ref() {
            Some(hw) if on => {
                let mem_pct = hw.mem.used / hw.mem.total.max(0.1) * 100.0;
                h("span")
                    .class("dmetrics")
                    .child(metric("CPU", hw.cpu, lvl(hw.cpu, 85.0, 97.0)))
                    .child(hw.gpu.as_ref().map(|g| metric("GPU", g.util, "")))
                    .child(metric("RAM", mem_pct, lvl(mem_pct, 88.0, 95.0)))
                    .into()
            }
            _ => h("span").class("doff").txt(off_text(d)).into(),
        })
        .child(chev())
        .into()
}

/// The readings of a device as one aligned list: CPU, GPU, RAM, VRAM, disk, temperature,
/// battery. One number each; cores, swap, sensor and GPU names are in the tooltips.
fn bars(hw: &crate::types::Hw) -> VNode {
    let mem_pct = hw.mem.used / hw.mem.total.max(0.1) * 100.0;
    let mut el = h("div")
        .class("dbars")
        .child(bar("CPU", hw.cpu, format!("{}%", num(js_round(hw.cpu))), lvl(hw.cpu, 85.0, 97.0), format!("{} cores, load {}", num(hw.cores), fixed(hw.load, 1))));
    if let Some(g) = hw.gpu.as_ref() {
        let mut tip = g.name.clone();
        if let Some(t) = g.temp {
            tip += &format!(", {}°C", num(t));
        }
        if let (Some(w), Some(cap)) = (g.watts, g.cap.filter(|c| *c != 0.0)) {
            tip += &format!(", {} of {} W", num(w), num(js_round(cap)));
        }
        el = el.child(bar("GPU", g.util, format!("{}%", num(js_round(g.util))), "", tip));
    }
    el = el.child(bar(
        "RAM",
        mem_pct,
        format!("{} / {} G", gb(hw.mem.used), num(js_round(hw.mem.total))),
        lvl(mem_pct, 88.0, 95.0),
        if hw.swap.used >= 0.1 { format!("swap {} G", gb(hw.swap.used)) } else { String::new() },
    ));
    if let Some(g) = hw.gpu.as_ref().filter(|g| g.total > 0.0) {
        el = el.child(bar(
            "VRAM",
            g.used / g.total * 100.0,
            format!("{} / {} G", gb(g.used / 1024.0), num(js_round(g.total / 1024.0))),
            "",
            if g.shared.unwrap_or(false) { "Memory the GPU driver holds for programs, of its limit (shared with the system RAM)".into() } else { String::new() },
        ));
    }
    if let Some(dk) = &hw.disk {
        let level = if dk.free < 10.0 {
            "crit"
        } else if dk.free / dk.total < 0.1 {
            "warn"
        } else {
            ""
        };
        el = el.child(bar("Disk", (1.0 - dk.free / dk.total.max(1.0)) * 100.0, format!("{} free", tb(dk.free)), level, format!("of {}", tb(dk.total))));
    }
    if let Some(t) = &hw.temp {
        el = el.child(bar("Temp", (t.c - 25.0) / 75.0 * 100.0, format!("{}°C", num(t.c)), lvl(t.c, 85.0, 95.0), t.label.clone()));
    }
    el.child(hw.bat.as_ref().map(battery)).into()
}

/// A section of the device sheet: the sheets' quiet heading over its content.
fn section(k: &str, v: impl Into<VNode>) -> VNode {
    h("div")
        .class("sdet-row")
        .child(h("div").class("sdet-k").txt(k))
        .child(v)
        .into()
}

/// The device sheet (the worker sheet's pattern): state, one line of facts, the readings, the
/// last hour; a health problem only when there is one. An unreachable device shows why, and
/// its last values dimmed.
pub fn sheet_view(a: &App, s: &Snapshot) -> VNode {
    let Some(sel) = a.overview.devices.selected.as_deref() else {
        return VNode::Empty;
    };
    let Some(d) = s.devices.iter().flatten().find(|d| d.name == sel) else {
        return VNode::Empty;
    };
    let hw = d.hw.as_ref();
    let on = d.state == "on";
    let workers = live_workers(s, &d.name, d.local);
    // One line of what matters besides the readings: who works here, the power, the uptime.
    let mut facts: Vec<String> = Vec::new();
    if workers > 0 {
        facts.push(format!(
            "{workers} worker{}{}",
            if workers > 1 { "s" } else { "" },
            if on { "" } else { " waiting" }
        ));
    }
    facts.extend(watts_text(d));
    if let Some(hw) = hw.filter(|_| on) {
        facts.push(format!("up {}", uptime(hw.uptime)));
    }
    let tip = hw.and_then(|h| h.model.clone()).unwrap_or_default();
    let has = |i: usize| d.hist.iter().any(|p| p.get(i).copied().flatten().is_some());
    sheet(
        &format!("device-sheet {} {}", if stale(d) { "stale" } else { "" }, if on { "" } else { "off" }),
        d.name.clone(),
        close,
        vec![
            device_icon(d, 18),
            h("h2").txt(d.name.clone()).into(),
            h("span")
                .class("chip")
                .style(format!("--c: {}", color(state_dot(&d.state))))
                .txt(if on { d.state.clone() } else { off_text(d) })
                .into(),
        ],
        |el| {
            el.child(when(!facts.is_empty(), || h("p").class("dline").title(tip.clone()).txt(facts.join(" · ")).into()))
            .child(match d.why.as_deref().filter(|w| !on && !w.is_empty()) {
                Some(w) => h("p").class("dwhy").txt(w).into(),
                None => VNode::Empty,
            })
            .child(d.health.as_ref().filter(|_| on).map(health_problem))
            .child(
                h("div")
                    .class("sdet")
                    .child(hw.map(|hw| if on { bars(hw) } else { section("Last values", bars(hw)) }))
                    .child(when(d.hist.len() >= 2, || {
                        section(
                            "Last hour",
                            h("div")
                                .class("trends")
                                .child(trend(&d.hist, 1, Some(100.0), "CPU", "%"))
                                .child(if has(4) {
                                    trend(&d.hist, 4, None, "Watts", " W")
                                } else {
                                    trend(&d.hist, 2, Some(100.0), "RAM", "%")
                                })
                                .child(when(has(5), || trend(&d.hist, 5, Some(100.0), "GPU", "%"))),
                        )
                    })),
            )
        },
    )
}

/// One shared resource (`resources.json` status JSON): the live app, leases held or waited for, the
/// last ship. Read-only.
fn resource_card(r: &Resource) -> VNode {
    let null = Value::Null;
    let d = r.data.as_ref().unwrap_or(&null);
    let off = r.state != "ok";
    let st = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
    let leases: Vec<&Value> = d
        .get("leases")
        .and_then(|l| l.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let held: Vec<&Value> = leases
        .iter()
        .copied()
        .filter(|l| st(l, "state").as_deref() == Some("held"))
        .collect();
    let wait: Vec<&Value> = leases
        .iter()
        .copied()
        .filter(|l| st(l, "state").as_deref() == Some("wait"))
        .collect();
    let live_class = d.get("live").and_then(|l| st(l, "class"));
    let sub = if off {
        format!(
            "{}{}",
            if r.state == "pending" {
                "asking…"
            } else {
                "offline"
            },
            r.at.map(|a| format!(" · values from {} ago", ago(a, now())))
                .unwrap_or_default()
        )
    } else {
        let mut p = Vec::new();
        if let Some(c) = &live_class {
            p.push(format!("live {c}"));
        }
        if let Some(sys) = d.get("system")
            && let Some(g) = sys
                .get("generation")
                .and_then(|g| g.as_f64())
                .filter(|g| *g != 0.0)
        {
            let rev = st(sys, "rev")
                .filter(|r| !r.is_empty())
                .map(|r| format!(" ({})", r.chars().take(8).collect::<String>()))
                .unwrap_or_default();
            p.push(format!("system-{}{rev}", num(g)));
        }
        if let Some(f) = d.get("disk_free_gb").and_then(|f| f.as_f64()) {
            p.push(format!("{} GB free", num(f)));
        }
        p.join(" · ")
    };
    let row = |l: &Value| -> VNode {
        let f = |k: &str| l.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0);
        let res = st(l, "res").unwrap_or_default();
        let ttl = l
            .get("ttl_until")
            .and_then(|x| x.as_f64())
            .filter(|t| *t != 0.0);
        h("div")
            .key(st(l, "id").unwrap_or_default())
            .class("rl")
            .title(format!(
                "{} {res} since {}{}",
                st(l, "id").unwrap_or_default(),
                clock(f("since") * 1000.0),
                ttl.map(|t| format!(", ttl until {}", clock(t * 1000.0)))
                    .unwrap_or_default()
            ))
            .child(
                h("span")
                    .class(format!(
                        "rr mono {}",
                        if res.contains(":X") { "x" } else { "" }
                    ))
                    .txt(res.replace(',', " ")),
            )
            .child(h("b").txt(st(l, "holder").unwrap_or_default()))
            .child(
                h("span")
                    .class("faint rw")
                    .txt(st(l, "why").unwrap_or_default()),
            )
            .child(
                h("span")
                    .class("faint mono")
                    .txt(ago(f("since") * 1000.0, now())),
            )
            .into()
    };
    let live = match live_class.as_deref() {
        Some("idle") => "working",
        Some("match") | Some("recording") => "needs",
        Some("down") => "error",
        _ => "idle",
    };
    let ship = d.get("last_ship").filter(|v| v.is_object());
    h("div")
        .key(format!("r-{}", r.name))
        .class(format!(
            "dcard rcard {}",
            if off { "stale off" } else { "" }
        ))
        .attr_if(off, "title", r.why.clone().unwrap_or_default())
        .child(
            h("div")
                .class("dh")
                .child(dot(if off { "offline" } else { live }, false))
                .child(h("b").class("dn").txt(r.name.clone()))
                .child(h("span").class("dm").txt("leases"))
                .child(h("span").class("sp"))
                .child(match r.at.filter(|a| *a != 0.0) {
                    Some(a) => h("span")
                        .class("dw mono")
                        .title("when the values were read")
                        .txt(format!("as of {}", ago(a, now())))
                        .into(),
                    None => VNode::Empty,
                }),
        )
        .child(h("div").class("dsub").txt(sub))
        .child(
            h("div")
                .class("rls")
                .kids(if held.is_empty() {
                    vec![
                        h("div")
                            .class("faint")
                            .txt(if off { "" } else { "free: no leases" })
                            .into(),
                    ]
                } else {
                    held.iter().map(|l| row(l)).collect::<Vec<_>>()
                })
                .child(when(!wait.is_empty(), || {
                    h("div").class("faint rq").txt("waiting").into()
                }))
                .kids(wait.iter().map(|l| row(l))),
        )
        .child(match ship {
            Some(sh) => {
                let f = |k: &str| sh.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0);
                h("div")
                    .class("dsub")
                    .title(st(sh, "run").unwrap_or_default())
                    .txt(format!(
                        "last ship {} {} · {} · {} ago",
                        st(sh, "rev")
                            .unwrap_or_default()
                            .chars()
                            .take(8)
                            .collect::<String>(),
                        st(sh, "result").unwrap_or_default(),
                        st(sh, "holder").unwrap_or_default(),
                        ago(f("at") * 1000.0, now())
                    ))
                    .into()
            }
            None => VNode::Empty,
        })
        .into()
}

pub fn view(s: &Snapshot) -> VNode {
    let ds = s.devices.clone().unwrap_or_default();
    let rs: Vec<&Resource> = s.resources.iter().flatten().collect();
    if ds.is_empty() && rs.is_empty() {
        return VNode::Empty;
    }
    h("section")
        .child(h("h3").class("sh").txt("Devices"))
        .child(when(!ds.is_empty(), || {
            h("div").class("list devs").kids(ds.iter().map(device_row)).into()
        }))
        .child(when(!rs.is_empty(), || {
            h("div")
                .class("dcards")
                .kids(rs.iter().map(|r| resource_card(r)))
                .into()
        }))
        .into()
}
