//! Devices for the dashboard (`web/devices.ts`): this machine (sampled every 5 s) and every
//! node (sampled by the node in each sync), each with its last sample and an hour of history.

use crate::app::App;
use perch_core::fs_util::read_json;
use perch_core::node::load_nodes;
use perch_core::store::node_live;
use perch_hw::{draw_watts, sample_hw, GpuOpt, SampleOpts};
use perch_types::{DeviceHealth, DeviceView, Hw, NodeState};
use std::collections::HashMap;
use std::sync::Mutex;

const HOUR: u64 = 3_600_000;
const STEP: u64 = 20_000; // one history point per 20 s at most: 180 points an hour

/// [time, CPU %, memory %, temperature °C, watts, GPU %]
type Point = [Option<f64>; 6];

#[derive(Default)]
pub struct Devices {
    hist: Mutex<HashMap<String, Vec<Point>>>,
    local: Mutex<Option<Hw>>,
}

impl Devices {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, device: &str, hw: &Hw) {
        let mut all = self.hist.lock().unwrap();
        let h = all.entry(device.to_string()).or_default();
        if let Some(last) = h.last()
            && (hw.at as f64) - last[0].unwrap_or(0.0) < STEP as f64
        {
            return;
        }
        let mem = ((hw.mem.used / hw.mem.total.max(0.1)) * 100.0).round();
        h.push([Some(hw.at as f64), Some(hw.cpu), Some(mem), hw.temp.as_ref().map(|t| t.c), draw_watts(hw), hw.gpu.as_ref().map(|g| g.util)]);
        let cut = hw.at.saturating_sub(HOUR) as f64;
        h.retain(|p| p[0].unwrap_or(0.0) >= cut);
    }

    /// Sample this machine (GPU included); called every 5 s.
    pub fn poll_local(&self) -> Hw {
        let hw = sample_hw(&SampleOpts { gpu: GpuOpt::Sample, ..Default::default() });
        self.record(&hw.host.clone(), &hw);
        *self.local.lock().unwrap() = Some(hw.clone());
        hw
    }

    pub fn state(&self, app: &App) -> Vec<DeviceView> {
        let me = perch_core::dead::hostname();
        let hist = self.hist.lock().unwrap();
        let h = |n: &str| hist.get(n).map(|v| v.iter().map(|p| p.to_vec()).collect()).unwrap_or_default();
        let local = self.local.lock().unwrap().clone();
        let mut out = vec![DeviceView {
            name: me.clone(),
            local: true,
            state: NodeState::On,
            since: None,
            why: None,
            target: None,
            note: None,
            agents: None,
            watts: local.as_ref().and_then(draw_watts),
            hw: local,
            hist: h(&me),
            health: read_json::<DeviceHealth>(&app.paths.health(&me)),
        }];
        for n in load_nodes(&app.paths) {
            let live = node_live(&app.paths, &n.name);
            let hw = live.as_ref().and_then(|l| l.hw.clone());
            out.push(DeviceView {
                name: n.name.clone(),
                local: false,
                // TS: "unknown" before the first sync; NodeState has no such value, so a node never
                // seen yet shows as off with why "not seen yet".
                state: live.as_ref().map_or(NodeState::Off, |l| l.state),
                since: live.as_ref().map(|l| l.since),
                why: live.as_ref().map_or(Some("not seen yet".into()), |l| l.why.clone()),
                target: Some(n.target.clone()),
                note: n.note.clone(),
                agents: Some(crate::nodes::agents_on(&app.paths, &n.name)),
                watts: hw.as_ref().and_then(draw_watts),
                hw,
                hist: h(&n.name),
                health: read_json::<DeviceHealth>(&app.paths.health(&n.name)),
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ServerConfig, WebOptions};
    use perch_core::Paths;
    use perch_types::HealthCheck;

    #[test]
    fn device_state_loads_optional_health_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let opts = WebOptions {
            home: tmp.path().to_path_buf(),
            dist: tmp.path().to_path_buf(),
            listen: vec![],
            tls: None,
            hostnames: vec![],
        };
        let app = App::new(&opts, ServerConfig::from_env(tmp.path()));
        let me = perch_core::dead::hostname();
        assert!(app.devices.state(&app)[0].health.is_none());

        std::fs::create_dir_all(paths.health_dir()).unwrap();
        let sample = DeviceHealth {
            host: me.clone(),
            at: 1_795_680_000_000,
            status: "warn".into(),
            summary: "disk: / 88% full".into(),
            checks: vec![HealthCheck {
                id: "disk".into(),
                status: "warn".into(),
                summary: "/ 88% full".into(),
                detail: Some("/ 88% (120G free)".into()),
            }],
        };
        std::fs::write(paths.health(&me), serde_json::to_vec(&sample).unwrap()).unwrap();
        let got = app.devices.state(&app)[0].health.clone();
        assert_eq!(got, Some(sample));
    }
}
