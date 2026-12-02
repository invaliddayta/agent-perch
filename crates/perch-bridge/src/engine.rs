//! Top-level deterministic `BridgeEngine` state machine driving boss, worker, and dormant modes.

use crate::boss::{boss_prompt, boss_tool_defs, boss_widget_lines, boss_workers_section, BossState};
use crate::dormant::DormantState;
use crate::protocol::*;
use crate::runtime::RuntimeState;
use crate::worker::{worker_prompt_for, worker_tool_defs, WorkerState};
use perch_core::paths::Paths;
use perch_core::store::{
    is_valid_name, list_agents, load_settings, read_picked, read_status, write_receipt,
};
use perch_types::*;
use std::path::PathBuf;

pub enum Agent {
    Boss(BossState),
    Worker(WorkerState),
}

impl Agent {
    fn handle_message(
        &mut self,
        rt: &mut RuntimeState,
        msg: &Msg,
        now: u64,
        cmds: &mut Vec<BridgeCommand>,
    ) {
        match self {
            Agent::Boss(boss) => boss.handle_message(rt, msg, now, cmds),
            Agent::Worker(worker) => worker.handle_message(rt, msg, now, cmds),
        }
    }
}

pub enum EngineMode {
    None,
    Active { rt: Box<RuntimeState>, agent: Agent },
    Dormant { dormant: Box<DormantState> },
}

pub struct BridgeEngine {
    pub paths: Paths,
    pub mode: EngineMode,
}

impl BridgeEngine {
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            mode: EngineMode::None,
        }
    }

    /// Directory to watch with `notify` once active (agent's `inbox/`).
    pub fn watch_dir(&self) -> Option<PathBuf> {
        match &self.mode {
            EngineMode::Active { rt, .. } => Some(self.paths.inbox(&rt.name)),
            _ => None,
        }
    }

    pub fn handle_host(&mut self, msg: HostMessage, now: u64) -> Vec<BridgeCommand> {
        let mut cmds = Vec::new();
        match msg {
            HostMessage::Init {
                pid,
                ppid,
                uptime_ms,
                env_role,
                env_name,
                env_dormant,
                recalled_role,
                tmux_session,
                columns,
            } => {
                let resolved = match env_role.as_deref() {
                    Some("boss") => Some(RememberedRole {
                        role: Role::Boss,
                        name: BOSS.to_string(),
                    }),
                    Some("worker") => Some(RememberedRole {
                        role: Role::Worker,
                        name: env_name.unwrap_or_default(),
                    }),
                    Some(_) => recalled_role,
                    // After a `/reload` from older code: find our pid in a `status.json`.
                    None => recalled_role.or_else(|| {
                        let since = now.saturating_sub(uptime_ms);
                        list_agents(&self.paths)
                            .into_iter()
                            .filter_map(|n| read_status(&self.paths, &n))
                            .find(|s| s.pid == pid && s.started.saturating_add(5000) >= since)
                            .map(|s| RememberedRole {
                                role: s.role,
                                name: s.name,
                            })
                    }),
                };
                let ready = match resolved {
                    Some(r) if r.role == Role::Boss => {
                        let tools = boss_tool_defs(&self.paths);
                        let rt = RuntimeState::new(
                            self.paths.clone(),
                            BOSS.to_string(),
                            Role::Boss,
                            pid,
                            tmux_session,
                        );
                        self.mode = EngineMode::Active {
                            rt: Box::new(rt),
                            agent: Agent::Boss(BossState::new(columns.unwrap_or(100))),
                        };
                        BridgeCommand::Ready {
                            mode: "boss".into(),
                            name: Some(BOSS.into()),
                            cache_retention: Some("long".into()),
                            remember_role: Some(RememberedRole {
                                role: Role::Boss,
                                name: BOSS.into(),
                            }),
                            tools,
                            done_flag: false,
                        }
                    }
                    Some(r) if is_valid_name(&r.name) && r.name != BOSS => {
                        let rt = RuntimeState::new(
                            self.paths.clone(),
                            r.name.clone(),
                            Role::Worker,
                            pid,
                            tmux_session,
                        );
                        let done_flag = rt.last_done_flag;
                        self.mode = EngineMode::Active {
                            rt: Box::new(rt),
                            agent: Agent::Worker(WorkerState::default()),
                        };
                        BridgeCommand::Ready {
                            mode: "worker".into(),
                            name: Some(r.name.clone()),
                            cache_retention: None,
                            remember_role: Some(r),
                            tools: worker_tool_defs(),
                            done_flag,
                        }
                    }
                    _ => {
                        let dormant = env_role.is_none() && env_dormant.as_deref() != Some("off");
                        self.mode = if dormant {
                            EngineMode::Dormant {
                                dormant: Box::new(DormantState::new(pid, ppid, tmux_session)),
                            }
                        } else {
                            EngineMode::None
                        };
                        BridgeCommand::Ready {
                            mode: if dormant { "dormant" } else { "none" }.into(),
                            name: None,
                            cache_retention: None,
                            remember_role: None,
                            tools: Vec::new(),
                            done_flag: false,
                        }
                    }
                };
                cmds.push(ready);
            }

            HostMessage::CacheWarmingQuery { id } => {
                let done = match &mut self.mode {
                    EngineMode::Active {
                        rt,
                        agent: Agent::Worker(_),
                    } => {
                        let d = read_status(&self.paths, &rt.name)
                            .map(|s| s.state == State::Done)
                            .unwrap_or_else(|| {
                                rt.status.as_ref().is_some_and(|s| s.state == State::Done)
                            });
                        rt.last_done_flag = d;
                        d
                    }
                    _ => false,
                };
                cmds.push(BridgeCommand::CacheWarmingReply { id, done });
            }

            HostMessage::SessionStart {
                cwd,
                session_file,
                session_name,
                model,
                thinking,
                has_ui,
                mode,
                context_usage,
                entries,
                branch,
                available_models,
                columns,
            } => match &mut self.mode {
                EngineMode::Active {
                    rt,
                    agent: Agent::Boss(boss),
                } => {
                    if let Some(cols) = columns
                        && cols > 0
                    {
                        boss.columns = cols;
                    }
                    boss.available_models = available_models;
                    let desired = load_settings(&self.paths).boss;
                    rt.start(
                        cwd,
                        session_file,
                        model,
                        thinking,
                        has_ui,
                        mode.clone(),
                        context_usage.as_ref(),
                        &entries,
                        &branch,
                        Some(&desired),
                        now,
                        &mut cmds,
                    );
                    boss.write_models(&self.paths, now);
                    boss.last_late_tick = now;
                    if has_ui && mode.as_deref() == Some("tui") {
                        boss.last_widget_tick = now;
                        cmds.push(BridgeCommand::SetWidget {
                            key: "perch".into(),
                            lines: boss_widget_lines(&self.paths, boss.columns, now),
                        });
                    }
                }
                EngineMode::Active {
                    rt,
                    agent: Agent::Worker(worker),
                } => {
                    let prev = rt.start(
                        cwd,
                        session_file,
                        model,
                        thinking,
                        has_ui,
                        mode,
                        context_usage.as_ref(),
                        &entries,
                        &branch,
                        None,
                        now,
                        &mut cmds,
                    );
                    worker.on_started(rt, prev.as_ref(), now, &mut cmds);
                }
                EngineMode::Dormant { dormant } => {
                    dormant.on_session_start(
                        &self.paths,
                        cwd,
                        session_file,
                        session_name,
                        model,
                        thinking,
                        has_ui,
                        mode,
                        now,
                    );
                }
                EngineMode::None => {}
            },

            HostMessage::SessionShutdown { reason, signal } => match &mut self.mode {
                EngineMode::Active { rt, .. } => {
                    rt.on_shutdown(reason.as_deref(), signal.as_deref(), now);
                }
                EngineMode::Dormant { dormant } => dormant.stop(&self.paths),
                EngineMode::None => {}
            },

            HostMessage::BeforeAgentStart {
                id,
                cwd,
                model,
                thinking,
                is_idle,
                has_pending,
            } => {
                let mut workers_section = None;
                let section = match &mut self.mode {
                    EngineMode::Active { rt, agent } => {
                        rt.cwd = cwd;
                        rt.current_model = model;
                        rt.current_thinking = thinking;
                        rt.is_idle = is_idle;
                        rt.has_pending = has_pending;
                        Some(match agent {
                            Agent::Boss(_) => {
                                let desired = load_settings(&self.paths).boss;
                                rt.sync_model(Some(&desired), &mut cmds);
                                workers_section = Some(boss_workers_section(&self.paths, now));
                                boss_prompt(&self.paths)
                            }
                            Agent::Worker(_) => worker_prompt_for(&self.paths, &rt.name, rt.routine),
                        })
                    }
                    _ => None,
                };
                cmds.push(BridgeCommand::BeforeAgentStartReply {
                    id,
                    system_prompt_section: section,
                    workers_section,
                });
            }

            HostMessage::AgentStart {
                cwd,
                is_idle,
                has_pending,
            } => {
                if let EngineMode::Active { rt, agent } = &mut self.mode {
                    if let Some(c) = cwd {
                        rt.cwd = c;
                    }
                    rt.is_idle = is_idle;
                    rt.has_pending = has_pending;
                    let had_starting = rt.starting_until > 0;
                    rt.starting_until = 0;
                    rt.last_assistant_text.clear();
                    rt.last_assistant_error = None;
                    rt.interrupted.clear();
                    if let Agent::Worker(worker) = agent {
                        worker.on_turn();
                    }
                    if rt.status.as_ref().is_some_and(|s| s.state != State::Working) {
                        rt.set_state(State::Working, Some(None), now, &mut cmds);
                    }
                    for m in read_picked(&self.paths, &rt.name) {
                        if m.held.is_some() {
                            write_receipt(
                                &self.paths,
                                &rt.name,
                                &m.msg.id,
                                "again",
                                Some("the next run started".into()),
                            );
                            rt.hand(m, now, &mut cmds, &mut |r, msg, c| {
                                agent.handle_message(r, msg, now, c)
                            });
                            rt.held_note(&mut cmds);
                        }
                    }
                    if had_starting {
                        rt.pump(now, &mut cmds, |r, msg, c| agent.handle_message(r, msg, now, c));
                    }
                }
            }

            HostMessage::AgentSettled {
                aborted,
                is_idle,
                has_pending,
                session_texts,
            } => {
                if let EngineMode::Active { rt, agent } = &mut self.mode {
                    rt.is_idle = is_idle;
                    rt.has_pending = has_pending;
                    rt.session_texts_cache = session_texts;
                    rt.tools.clear();
                    rt.update_busy_tool();
                    if aborted && !rt.perch_abort {
                        rt.interrupted = read_picked(&self.paths, &rt.name)
                            .into_iter()
                            .filter(|m| m.pid == Some(rt.host_pid))
                            .map(|m| m.msg.id)
                            .collect();
                    }
                    rt.perch_abort = false;
                    if aborted {
                        rt.aborted_at = now;
                        rt.next_pump_at = Some(now + 200);
                    }
                    let err = rt.last_assistant_error.clone();
                    match agent {
                        Agent::Boss(boss) => boss.on_settled(rt, err, now, &mut cmds),
                        Agent::Worker(worker) => {
                            let text = rt.last_assistant_text.clone();
                            worker.on_settled(rt, aborted, &text, err, now, &mut cmds);
                        }
                    }
                }
            }

            HostMessage::ToolExecutionStart {
                tool_call_id,
                tool_name,
                command,
                parent_tool_call_id,
            } => {
                if let EngineMode::Active { rt, agent } = &mut self.mode {
                    if parent_tool_call_id.is_none() {
                        if let Agent::Worker(worker) = agent {
                            worker.on_tool_start(&tool_name);
                        }
                        let detail = command.map(|c| {
                            let one_line: String = c.split_whitespace().collect::<Vec<_>>().join(" ");
                            one_line.chars().take(120).collect()
                        });
                        rt.tools.insert(
                            tool_call_id,
                            ActiveTool {
                                name: tool_name,
                                since: now,
                                detail,
                            },
                        );
                        rt.update_busy_tool();
                    }
                    rt.roll(1, now);
                    rt.save(false, now);
                }
            }

            HostMessage::ToolExecutionEnd { tool_call_id } => {
                if let EngineMode::Active { rt, .. } = &mut self.mode
                    && rt.tools.remove(&tool_call_id).is_some()
                {
                    rt.update_busy_tool();
                    rt.save(false, now);
                }
            }

            HostMessage::MessageEnd {
                role,
                text,
                images,
                stop_reason,
                error_message,
                cost_total,
                total_tokens,
                context_usage,
                branch,
            } => {
                if let EngineMode::Active { rt, agent } = &mut self.mode {
                    if role == "assistant" {
                        rt.last_assistant_text = text.clone();
                        rt.last_assistant_error = if stop_reason.as_deref() == Some("error") {
                            Some(error_message.unwrap_or_else(|| "error".into()))
                        } else {
                            None
                        };
                        rt.set_context(context_usage.as_ref(), &branch);
                        if let Some(ref mut st) = rt.status {
                            st.cost += cost_total;
                            st.tokens = st.tokens.saturating_add(total_tokens);
                        }
                        rt.save(false, now);
                    } else if role == "user" {
                        rt.mark_landed(&text);
                    }
                    match agent {
                        Agent::Boss(boss) => boss.on_message_end(
                            &self.paths,
                            &role,
                            &text,
                            &images,
                            stop_reason.as_deref(),
                        ),
                        Agent::Worker(worker) => worker.on_message_end(&role, &text),
                    }
                }
            }

            HostMessage::SessionCompact {
                context_usage,
                branch,
            } => {
                if let EngineMode::Active { rt, .. } = &mut self.mode {
                    rt.set_context(context_usage.as_ref(), &branch);
                    if let Some(ref mut st) = rt.status {
                        st.compacted = Some(now);
                    }
                    rt.save(true, now);
                }
            }

            HostMessage::ModelSelect { model } => match &mut self.mode {
                EngineMode::Active { rt, .. } => {
                    rt.current_model = Some(model.clone());
                    if let Some(ref mut st) = rt.status {
                        st.model = Some(model);
                    }
                    rt.save(true, now);
                }
                EngineMode::Dormant { dormant } => dormant.model = Some(model),
                EngineMode::None => {}
            },

            HostMessage::ThinkingLevelSelect { level } => match &mut self.mode {
                EngineMode::Active { rt, .. } => {
                    rt.current_thinking = Some(level.clone());
                    if let Some(ref mut st) = rt.status {
                        st.thinking = Some(level);
                    }
                    rt.save(true, now);
                }
                EngineMode::Dormant { dormant } => dormant.thinking = Some(level),
                EngineMode::None => {}
            },

            HostMessage::Signal { signal } => {
                if let EngineMode::Active { rt, .. } = &mut self.mode {
                    rt.on_signal(&signal, now);
                }
            }

            HostMessage::ToolCall {
                id,
                name,
                params,
                available_models,
            } => {
                let res = match &mut self.mode {
                    EngineMode::Active {
                        agent: Agent::Boss(boss),
                        ..
                    } => boss.execute_tool(
                        &self.paths,
                        &name,
                        &params,
                        available_models.as_deref(),
                        now,
                    ),
                    EngineMode::Active {
                        rt,
                        agent: Agent::Worker(worker),
                    } => worker.execute_tool(rt, &name, &params, now),
                    _ => Err(format!("perch is not active for tool `{name}`")),
                };
                cmds.push(BridgeCommand::ToolResult {
                    id,
                    ok: res.is_ok(),
                    text: res.as_ref().ok().cloned(),
                    error: res.err(),
                });
            }

            HostMessage::ModelsUpdate { available_models } => {
                if let EngineMode::Active {
                    agent: Agent::Boss(boss),
                    ..
                } = &mut self.mode
                    && !available_models.is_empty()
                {
                    boss.available_models = available_models;
                    boss.write_models(&self.paths, now);
                }
            }

            HostMessage::StateReport {
                is_idle,
                has_pending,
                cwd,
                model,
                thinking,
                session_file,
                session_name,
                columns,
                session_texts,
            } => match &mut self.mode {
                EngineMode::Active { rt, agent } => {
                    rt.is_idle = is_idle;
                    rt.has_pending = has_pending;
                    if let Some(c) = cwd {
                        rt.cwd = c;
                    }
                    if let Some(m) = model {
                        rt.current_model = Some(m);
                    }
                    if let Some(t) = thinking {
                        rt.current_thinking = Some(t);
                    }
                    if let Agent::Boss(boss) = agent
                        && let Some(cols) = columns
                        && cols > 0
                    {
                        boss.columns = cols;
                    }
                    if let Some(texts) = session_texts {
                        rt.session_texts_cache = texts;
                    }
                }
                EngineMode::Dormant { dormant } => {
                    if let Some(c) = cwd {
                        dormant.cwd = c;
                    }
                    if session_file.is_some() {
                        dormant.session_file = session_file;
                    }
                    if session_name.is_some() {
                        dormant.session_name = session_name;
                    }
                    if model.is_some() {
                        dormant.model = model;
                    }
                    if thinking.is_some() {
                        dormant.thinking = thinking;
                    }
                }
                EngineMode::None => {}
            },
        }
        cmds
    }

    /// Triggered by `notify` watcher when a file changes in `inbox/`.
    pub fn on_inbox_event(&mut self, now: u64) -> Vec<BridgeCommand> {
        let mut cmds = Vec::new();
        if let EngineMode::Active { rt, agent } = &mut self.mode {
            rt.pump(now, &mut cmds, |r, msg, c| agent.handle_message(r, msg, now, c));
        }
        cmds
    }

    /// Periodic tick (drives 2s inbox poll, 15s heartbeat/activity roll, 3s widget/dormant poll,
    /// late-mail checks, delayed recovery note, and delayed `close_tmux` kills).
    pub fn tick(&mut self, now: u64) -> Vec<BridgeCommand> {
        let mut cmds = Vec::new();
        match &mut self.mode {
            EngineMode::Active { rt, agent } => {
                if rt.dirty_save_at.is_some_and(|at| now >= at) {
                    rt.save(true, now);
                }
                let due_pump = rt.next_pump_at.is_some_and(|at| now >= at)
                    || now.saturating_sub(rt.last_pump_tick) >= 2000;
                if due_pump && rt.is_started() {
                    rt.next_pump_at = None;
                    rt.pump(now, &mut cmds, |r, msg, c| agent.handle_message(r, msg, now, c));
                }
                if rt.is_started() && now.saturating_sub(rt.last_heartbeat_tick) >= 15_000 {
                    rt.last_heartbeat_tick = now;
                    rt.roll(0, now);
                    rt.save(true, now);
                }
                match agent {
                    Agent::Boss(boss) => boss.tick(rt, now, &mut cmds),
                    Agent::Worker(worker) => worker.tick(rt, now, &mut cmds),
                }
            }
            EngineMode::Dormant { dormant } => {
                let Some(worker_name) = dormant.tick(&self.paths, now) else {
                    return cmds;
                };
                let mut rt = RuntimeState::new(
                    self.paths.clone(),
                    worker_name.clone(),
                    Role::Worker,
                    dormant.host_pid,
                    dormant.tmux_session.clone(),
                );
                let prev = rt.start(
                    dormant.cwd.clone(),
                    dormant.session_file.clone(),
                    dormant.model.clone(),
                    dormant.thinking.clone(),
                    dormant.has_ui,
                    dormant.mode.clone(),
                    None,
                    &[],
                    &[],
                    None,
                    now,
                    &mut cmds,
                );
                let mut worker = WorkerState::default();
                worker.on_started(&rt, prev.as_ref(), now, &mut cmds);
                cmds.push(BridgeCommand::AdoptAsWorker {
                    name: worker_name.clone(),
                    tools: worker_tool_defs(),
                    done_flag: rt.last_done_flag,
                });
                let prompt = DormantState::adopt_prompt(&self.paths, &worker_name);
                rt.deliver(&prompt, false, &[], now, &mut cmds);
                self.mode = EngineMode::Active {
                    rt: Box::new(rt),
                    agent: Agent::Worker(worker),
                };
            }
            EngineMode::None => {}
        }
        cmds
    }
}
