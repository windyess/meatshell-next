use super::*;

pub(super) fn apply_session_event_to_window(
    win: &AppWindow,
    editor: &EditorWindow,
    window_id: u64,
    tab_id: &str,
    event: SessionEvent,
    bufs: &TermBuffers,
    gates: &RenderGates,
    statuses: &TabStatuses,
    local: &LocalSnap,
    local_net_hist: &NetHist,
) {
    let tabs_rc = win.get_tabs();
    let terminals_rc = win.get_terminals();
    // `ModelRc::as_any` lets us downcast to the concrete `VecModel<T>`.
    let tabs = tabs_rc
        .as_any()
        .downcast_ref::<VecModel<TabInfo>>()
        .expect("tabs model must be a VecModel");
    let terminals = terminals_rc
        .as_any()
        .downcast_ref::<VecModel<TerminalState>>()
        .expect("terminals model must be a VecModel");

    let update_terminal = |mutator: &dyn Fn(&mut TerminalState)| {
        for i in 0..terminals.row_count() {
            if let Some(mut row) = terminals.row_data(i) {
                if row.id.as_str() == tab_id {
                    mutator(&mut row);
                    terminals.set_row_data(i, row);
                    break;
                }
            }
        }
    };
    let update_tab = |mutator: &dyn Fn(&mut TabInfo)| {
        for i in 0..tabs.row_count() {
            if let Some(mut row) = tabs.row_data(i) {
                if row.id.as_str() == tab_id {
                    mutator(&mut row);
                    tabs.set_row_data(i, row);
                    break;
                }
            }
        }
        // The per-pane tab strips (v0.5 split panes) render snapshots copied from
        // `tabs_model`, so they don't track this change on their own — propagate
        // it into each pane's tab sub-model too (e.g. so the connected dot turns
        // green without needing a tab switch).
        let panes = win.get_panes();
        if let Some(pm) = panes.as_any().downcast_ref::<VecModel<PaneInfo>>() {
            for pi in 0..pm.row_count() {
                let Some(pane) = pm.row_data(pi) else {
                    continue;
                };
                let Some(tm) = pane.tabs.as_any().downcast_ref::<VecModel<TabInfo>>() else {
                    continue;
                };
                for ti in 0..tm.row_count() {
                    if let Some(mut row) = tm.row_data(ti) {
                        if row.id.as_str() == tab_id {
                            mutator(&mut row);
                            tm.set_row_data(ti, row);
                            break;
                        }
                    }
                }
            }
        }
    };

    match event {
        SessionEvent::Status(status) => {
            update_terminal(&|t| t.status = status.clone().into());
        }
        SessionEvent::Output(chunk) => {
            // Synthetic Output (disconnect hint, editor error, …) — rare, already
            // on the UI thread. Live shell output is ingested on the pump thread.
            let _ = ingest_terminal_output(bufs, tab_id, chunk.as_bytes());
            request_tab_render_from_ui(win.as_weak(), tab_id, bufs, gates);
        }
        SessionEvent::Connected => {
            update_tab(&|t| t.connected = true);
            update_terminal(&|t| t.status = crate::i18n::t("已连接", "Connected").into());
            if let Some(st) = statuses.lock().unwrap().get_mut(tab_id) {
                st.state = 1;
            }
            if win.get_active_tab_id().as_str() == tab_id
                && (sidebar_updates_visible(win) || win.get_system_info_window_open())
            {
                refresh_sidebar(win, statuses, local, local_net_hist);
            }
        }
        SessionEvent::Closed(reason) => {
            // A disconnected tab remains open for Enter-to-reconnect, but it
            // must not retain the old firehose scrollback while idle. Keep the
            // tab, its status, and the currently visible screen; only release
            // the raw replay stream and deep history, then append the
            // reconnect hint below onto what was already on screen (#451).
            if let Some(h) = crate::app::term_buf(bufs, tab_id) {
                let mut b = h.lock().unwrap();
                if let Some(log) = b.session_log.as_mut() {
                    log.note(&format!("disconnected: {reason}"));
                }
            }
            // Print the hint into the terminal itself (FinalShell-style), via a
            // synthetic Output event so it reuses the normal render path (#79).
            apply_session_event_to_window(
                win,
                editor,
                window_id,
                tab_id,
                SessionEvent::Output(format!(
                    "\r\n\x1b[31m{}\x1b[0m\r\n",
                    crate::i18n::t(
                        "连接已断开,按 Enter 重新连接",
                        "Disconnected — press Enter to reconnect"
                    )
                )),
                bufs,
                gates,
                statuses,
                local,
                local_net_hist,
            );
            update_tab(&|t| t.connected = false);
            update_terminal(&|t| {
                t.status = format!("{} — {reason}", crate::i18n::t("已断开", "Disconnected")).into()
            });
            if let Some(st) = statuses.lock().unwrap().get_mut(tab_id) {
                st.state = 2;
            }
            if win.get_active_tab_id().as_str() == tab_id
                && (sidebar_updates_visible(win) || win.get_system_info_window_open())
            {
                refresh_sidebar(win, statuses, local, local_net_hist);
            }
        }
        SessionEvent::ResourceStats {
            cpu_percent,
            mem_used_kib,
            mem_total_kib,
            swap_used_kib,
            swap_total_kib,
            net,
            net_ips,
            disks,
            current_user: _,
            procs: _,
            sys,
        } => {
            if let Some(st) = statuses.lock().unwrap().get_mut(tab_id) {
                st.cpu = cpu_percent;
                st.mem_used_kib = mem_used_kib;
                st.mem_total_kib = mem_total_kib;
                st.swap_used_kib = swap_used_kib;
                st.swap_total_kib = swap_total_kib;
                st.net = net;
                st.net_ips = net_ips;
                st.disks = disks;
                if let Some(sys) = sys {
                    st.sys = sys;
                }
                // A sample means the channel is alive → treat as connected.
                if st.state != 1 {
                    st.state = 1;
                }
                // Append the selected interface's total rate to its sparkline.
                let (_, rx, tx) = selected_iface(st);
                push_ring(&mut st.net_hist, (rx + tx) as f32);
            }
            if win.get_active_tab_id().as_str() == tab_id
                && (sidebar_updates_visible(win) || win.get_system_info_window_open())
            {
                refresh_sidebar(win, statuses, local, local_net_hist);
            }
        }
        SessionEvent::ProcessStats {
            current_user,
            procs,
        } => {
            if let Some(st) = statuses.lock().unwrap().get_mut(tab_id) {
                if !current_user.is_empty() {
                    st.user = current_user;
                }
                st.procs = procs;
            }
            if win.get_active_tab_id().as_str() == tab_id {
                refresh_process_model(win, statuses);
            }
        }
        SessionEvent::TunnelUpdate(rows) => {
            let items = rows
                .into_iter()
                .map(|r| TunnelInfo {
                    id: r.id.into(),
                    name: r.name.into(),
                    kind: r.kind.clone().into(),
                    bind: format!("{}:{}", r.bind_addr, r.bind_port).into(),
                    target: if r.kind == "dynamic" {
                        "SOCKS5".into()
                    } else if r.host.is_empty() || r.host_port == 0 {
                        "".into()
                    } else {
                        format!("{}:{}", r.host, r.host_port).into()
                    },
                    status: r.status.into(),
                    active: r.active,
                    rule_name: r.rule_name.into(),
                    bind_addr: r.bind_addr.into(),
                    listen_port: r.bind_port.to_string().into(),
                    target_host: r.host.into(),
                    target_port: if r.host_port == 0 {
                        "".into()
                    } else {
                        r.host_port.to_string().into()
                    },
                    auto_start: r.auto_start,
                    saved: r.saved,
                    failed: r.failed,
                })
                .collect::<Vec<_>>();
            update_terminal(&|t| {
                t.tunnels = ModelRc::from(std::rc::Rc::new(VecModel::from(items.clone())));
            });
            if win.get_active_tab_id().as_str() == tab_id {
                sync_sidebar_tunnels(win);
            }
        }
        SessionEvent::TunnelNotice { error, message } => {
            if win.get_active_tab_id().as_str() == tab_id {
                win.set_tunnel_client_hint_error(error);
                win.set_tunnel_client_hint(message.into());
            }
        }

        // --- SFTP events ---------------------------------------------------
        SessionEvent::CwdChanged(path) => {
            // Just update the displayed path; the pump thread already sent
            // SftpCommand::ListDir so a SftpEntries event is inbound.
            update_terminal(&|t| {
                t.sftp_path = path.clone().into();
                t.sftp_loading = true;
            });
        }
        SessionEvent::SftpEntries { path, entries } => {
            // Owner-name follow-up: patch columns in place when the listing is
            // unchanged, avoiding a second full VecModel rebuild. Stale enrich
            // for a previous folder is dropped in the SFTP worker via
            // `last_published` before it reaches here.
            if try_patch_sftp_owners(terminals, tab_id, &path, &entries) {
                update_terminal(&|t| t.sftp_loading = false);
                return;
            }
            // Format, icon lookup and sort run off this thread. The UI only
            // swaps in the finished model. `sftp_selected_count` is cleared
            // there too: the rebuilt rows are all unchecked, but the counter
            // is a separate field and would otherwise keep a stale batch.
            let (sort_key, sort_dir) = (0..terminals.row_count())
                .find_map(|i| {
                    let row = terminals.row_data(i)?;
                    (row.id.as_str() == tab_id).then(|| {
                        (row.sftp_sort_key.to_string(), row.sftp_sort_dir)
                    })
                })
                .unwrap_or_else(|| {
                    (
                        SFTP_DEFAULT_SORT_KEY.to_string(),
                        SFTP_DEFAULT_SORT_DIR,
                    )
                });
            schedule_sftp_listing(win, tab_id, path, entries, sort_key, sort_dir);
        }
        SessionEvent::SftpStatus(msg) => {
            update_terminal(&|t| t.sftp_status = msg.clone().into());
        }
        SessionEvent::SftpError(msg) => {
            // Show the reason and stop the spinner; leave the current listing in
            // place so a failed navigation doesn't blank the panel (#112).
            update_terminal(&|t| {
                t.sftp_status = msg.clone().into();
                t.sftp_loading = false;
            });
        }
        SessionEvent::SftpFileText {
            path,
            name,
            content,
            edit,
            error,
        } => {
            if error.is_empty() {
                // Open the built-in viewer/editor (#70).
                editor.set_editor_tab_id(tab_id.into());
                editor.set_editor_path(path.into());
                editor.set_editor_name(name.into());
                editor_syntax::refresh(editor, &content);
                editor.set_editor_content(content.into());
                editor.set_editor_readonly(!edit);
                editor.set_editor_dirty(false);
                editor.set_editor_open(true);
                let _ = editor.show();
                editor.window().with_winit_window(|ww| ww.focus_window());
            } else {
                // Couldn't open as text. The SFTP status line alone is easy to
                // miss (looks like "nothing happened"), so also print the reason
                // into the terminal via a synthetic Output event (#70).
                apply_session_event_to_window(
                    win,
                    editor,
                    window_id,
                    tab_id,
                    SessionEvent::Output(format!(
                        "\r\n[meatshell] {} {}: {}\r\n",
                        crate::i18n::t("无法打开", "Cannot open"),
                        name,
                        error
                    )),
                    bufs,
                    gates,
                    statuses,
                    local,
                    local_net_hist,
                );
                update_terminal(&|t| t.sftp_status = error.clone().into());
            }
        }
        SessionEvent::SftpTreeUpdate(nodes) => {
            let slint_nodes: Vec<SftpTreeNode> = nodes
                .iter()
                .map(|n| SftpTreeNode {
                    path: n.path.clone().into(),
                    name: n.name.clone().into(),
                    depth: n.depth as i32,
                    expanded: n.expanded,
                    has_children: n.has_children,
                })
                .collect();
            let model = ModelRc::from(std::rc::Rc::new(VecModel::from(slint_nodes)));
            update_terminal(&|t| t.sftp_tree_nodes = model.clone());
        }
        SessionEvent::SftpTransfer {
            id,
            name,
            is_upload,
            transferred,
            total,
            state,
            msg,
        } => {
            let speed = if state == 0 {
                live_transfer_speed(&id, transferred)
                    .map(|rate| format_bytes_per_sec(rate))
                    .unwrap_or_default()
            } else {
                forget_transfer_speed(&id);
                String::new()
            };
            let detail = match state {
                // On error, show the actual message when we have one.
                2 => {
                    if msg.is_empty() {
                        t("失败", "Failed").to_string()
                    } else {
                        msg
                    }
                }
                1 => t("已完成", "Done").to_string(),
                // Remote-side prep (e.g. tar packing) before bytes start flowing (#100).
                3 => t("文件准备中", "Preparing...").to_string(),
                // User-cancelled transfer (#100).
                4 => t("已取消", "Cancelled").to_string(),
                // Paused via Pause All.
                5 => t("已暂停", "Paused").to_string(),
                _ => {
                    if total > 0 {
                        format!("{}/{}", format_size(transferred), format_size(total))
                    } else {
                        format_size(transferred)
                    }
                }
            };
            let percent = if state == 1 {
                1.0
            } else if total > 0 {
                (transferred as f32 / total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let rec = TransferInfo {
                id: id.clone().into(),
                name: name.into(),
                detail: detail.into(),
                speed: speed.into(),
                percent,
                state: state as i32,
                is_upload,
            };
            if let Some(model) = win
                .get_transfers()
                .as_any()
                .downcast_ref::<VecModel<TransferInfo>>()
            {
                let mut found = None;
                for i in 0..model.row_count() {
                    if let Some(row) = model.row_data(i) {
                        if row.id.as_str() == id.as_str() {
                            found = Some(i);
                            break;
                        }
                    }
                }
                match found {
                    Some(i) => model.set_row_data(i, rec),
                    None => model.insert(0, rec), // newest at top
                }
                // Drive the breathing indicator on the Transfers toolbar button:
                // `true` while any row is active (0) or preparing (3). Paused (5)
                // does not breathe — nothing is moving until Resume All.
                let has_active = (0..model.row_count()).any(|i| {
                    model
                        .row_data(i)
                        .map(|r| r.state == 0 || r.state == 3)
                        .unwrap_or(false)
                });
                win.set_has_active_transfers(has_active);
            }
        }
        SessionEvent::HostKeyPrompt {
            host,
            port,
            key_type,
            fingerprint,
            changed,
            responder,
        } => {
            enqueue_hostkey_prompt(
                win,
                window_id,
                host,
                port,
                key_type,
                fingerprint,
                changed,
                responder,
            );
        }
        SessionEvent::CredentialPrompt {
            session_id,
            host,
            user,
            need_user,
            need_password,
            responder,
        } => {
            enqueue_cred_prompt(
                win,
                window_id,
                session_id,
                host,
                user,
                need_user,
                need_password,
                responder,
            );
        }
        SessionEvent::MfaPrompt {
            session_id,
            host,
            prompt,
            echo,
            responder,
        } => {
            enqueue_mfa_prompt(win, window_id, session_id, host, prompt, echo, responder);
        }
        SessionEvent::SpeedTest {
            phase,
            instant,
            up_avg,
            down_avg,
            up_bytes,
            down_bytes,
            message,
        } => {
            if win.get_speed_tab_id().as_str() != tab_id {
                return;
            }
            let rate = |bytes: u64, avg: u64| -> SharedString {
                if bytes == 0 {
                    "—".into()
                } else {
                    format!(
                        "{} · {}",
                        format_bytes_per_sec(avg),
                        format_size(bytes)
                    )
                    .into()
                }
            };
            let phase_text = match phase {
                0 => t("正在上传", "Uploading"),
                1 => t("正在下载", "Downloading"),
                2 => t("完成", "Finished"),
                4 => t("已停止", "Stopped"),
                _ => t("失败", "Failed"),
            };
            win.set_speed_phase(phase_text.into());
            win.set_speed_live(if phase <= 1 {
                format_bytes_per_sec(instant).into()
            } else {
                "—".into()
            });
            win.set_speed_up(rate(up_bytes, up_avg));
            win.set_speed_down(rate(down_bytes, down_avg));
            if !message.is_empty() {
                win.set_speed_detail(message.into());
            }
            win.set_speed_running(phase <= 1);
        }
        SessionEvent::CommandRan(cmd) => {
            // A command typed directly in the terminal, captured via the shell
            // hook (#113). Record it in the same command-box history, reusing the
            // de-dup/move-to-end logic, and refresh the model.
            HISTORY_STORE.with(|s| {
                if let Some(store) = s.borrow().as_ref() {
                    {
                        let mut st = store.borrow_mut();
                        st.push_command_history(cmd);
                        let _ = st.save();
                    }
                    win.set_command_history(history_model(&store.borrow()));
                }
            });
        }
    }
}

thread_local! {
    /// Last byte count and time for each active transfer, so the list can show
    /// a live rate. Touched only on the Slint event-loop thread.
    static TRANSFER_SAMPLES: RefCell<HashMap<String, TransferSample>> =
        RefCell::new(HashMap::new());
}

struct TransferSample {
    bytes: u64,
    at: std::time::Instant,
    speed: u64,
}

fn live_transfer_speed(id: &str, transferred: u64) -> Option<u64> {
    TRANSFER_SAMPLES.with(|samples| {
        let mut samples = samples.borrow_mut();
        let now = std::time::Instant::now();
        let prev = samples
            .get(id)
            .map(|sample| (sample.bytes, sample.at, sample.speed));
        let Some((prev_bytes, prev_at, prev_speed)) = prev else {
            samples.insert(
                id.to_string(),
                TransferSample {
                    bytes: transferred,
                    at: now,
                    speed: 0,
                },
            );
            return None;
        };
        if transferred < prev_bytes {
            samples.insert(
                id.to_string(),
                TransferSample {
                    bytes: transferred,
                    at: now,
                    speed: 0,
                },
            );
            return None;
        }
        let elapsed = now.saturating_duration_since(prev_at);
        if elapsed < std::time::Duration::from_millis(80) {
            return (prev_speed > 0).then_some(prev_speed);
        }
        let instant = ((transferred - prev_bytes) as u128 * 1000
            / elapsed.as_millis().max(1)) as u64;
        let speed = smooth_transfer_speed(prev_speed, instant);
        samples.insert(
            id.to_string(),
            TransferSample {
                bytes: transferred,
                at: now,
                speed,
            },
        );
        Some(speed)
    })
}

fn forget_transfer_speed(id: &str) {
    TRANSFER_SAMPLES.with(|samples| {
        samples.borrow_mut().remove(id);
    });
}

fn smooth_transfer_speed(previous: u64, instant: u64) -> u64 {
    if previous == 0 {
        instant
    } else {
        previous.saturating_mul(3).saturating_add(instant) / 4
    }
}

thread_local! {
    /// The config store, made reachable from the Slint-thread event handler so
    /// terminal-captured commands (#113) can be appended to history. Set once at
    /// startup; only touched on the Slint event-loop thread.
    pub(super) static HISTORY_STORE: RefCell<Option<Rc<RefCell<ConfigStore>>>> = const { RefCell::new(None) };
}

// ---------------------------------------------------------------------------
// Host-key confirmation (#109-5)
// ---------------------------------------------------------------------------

thread_local! {
    /// Prompts awaiting a decision; the front one is shown. Lives on the Slint
    /// event-loop thread (all access is from there).
    pub(super) static HOSTKEY_QUEUE: RefCell<VecDeque<PendingHostKey>> = RefCell::new(VecDeque::new());
    /// host:port → decision, remembered for this run so a duplicate prompt
    /// (second connection to the same host) is answered without a new dialog.
    pub(super) static HOSTKEY_DECIDED: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

#[cfg(test)]
mod tests {
    use super::smooth_transfer_speed;

    #[test]
    fn live_speed_follows_the_latest_sample() {
        assert_eq!(smooth_transfer_speed(0, 4_000_000), 4_000_000);
        assert_eq!(smooth_transfer_speed(4_000_000, 8_000_000), 5_000_000);
    }
}
