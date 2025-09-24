use {
    crate::{
        app::{
            BUS_NAME, COMBINED_CONTRAST_CAP, DisplayRecord, DisplayRecordWire, FEATURE_COMBINED,
            INTERFACE, MAX_COMBINED_ABSOLUTE, MAX_COMBINED_RELATIVE, MAX_STANDARD_ABSOLUTE,
            MAX_STANDARD_RELATIVE, METHOD_APPLY_CHANGE, METHOD_LIST_DISPLAYS, OBJECT_PATH,
            VCP_BRIGHTNESS, VCP_CONTRAST, ValueChange, percent_to_raw, raw_to_percent,
        },
        display::{self, DisplayInfo},
    },
    anyhow::{Context, Result, anyhow, bail, ensure},
    dbus::blocking::{Connection, stdintf::org_freedesktop_dbus::RequestNameReply},
    dbus_crossroads::{Crossroads, MethodErr},
    ddc::{Ddc, FeatureCode},
    std::{
        cmp::Ordering,
        collections::{HashMap, hash_map::Entry},
        sync::mpsc::{self, RecvTimeoutError, Sender},
        thread,
        time::Duration,
    },
};

const SMOOTH_INTERVAL: Duration = Duration::from_millis(20);
const SMOOTH_STEP_DIVIDER: u16 = 6;
const SMOOTH_MIN_STEP: u16 = 1;
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

pub fn run_daemon() -> Result<()> {
    let connection = Connection::new_session().context("connecting to session bus")?;
    match connection.request_name(BUS_NAME, false, true, false)? {
        RequestNameReply::PrimaryOwner => {}
        RequestNameReply::InQueue => bail!("dbus name {BUS_NAME} already taken (in queue)"),
        RequestNameReply::Exists | RequestNameReply::AlreadyOwner => {
            bail!("dbus name {BUS_NAME} is already owned")
        }
    }

    let state = DaemonState::initialise().context("initialising daemon state")?;

    let mut crossroads = Crossroads::new();
    let iface_token = crossroads.register(INTERFACE, |ifc| {
        ifc.method(
            METHOD_LIST_DISPLAYS,
            (),
            ("records",),
            |_, data: &mut DaemonState, ()| Ok((data.list_records(),)),
        );
        ifc.method(
            METHOD_APPLY_CHANGE,
            (
                "feature",
                "is_relative",
                "value",
                "selectors",
                "fast",
                "verbose",
            ),
            ("responses",),
            |_,
             data: &mut DaemonState,
             (feature, is_relative, value, selectors, fast, verbose): (
                u8,
                bool,
                i32,
                Vec<String>,
                bool,
                bool,
            )| {
                match data.handle_apply(feature, is_relative, value, &selectors, fast, verbose) {
                    Ok(responses) => Ok((responses,)),
                    Err(err) => Err(MethodErr::failed(&err.to_string())),
                }
            },
        );
    });
    crossroads.insert(OBJECT_PATH, &[iface_token], state);

    eprintln!("mcng daemon ready on {BUS_NAME}{OBJECT_PATH}");

    crossroads
        .serve(&connection)
        .context("serving dbus requests")?;
    Ok(())
}

struct DaemonState {
    handles: Vec<DisplayHandle>,
    unsupported: Vec<DisplayInfo>,
}

impl DaemonState {
    fn initialise() -> Result<Self> {
        let infos = display::discover().context("discovering displays")?;
        let mut handles = Vec::new();
        let mut unsupported = Vec::new();

        for info in infos {
            if info.supported {
                let sender = spawn_display_worker(info.clone()).context("spawning worker")?;
                handles.push(DisplayHandle { info, sender });
            } else {
                unsupported.push(info);
            }
        }

        Ok(Self {
            handles,
            unsupported,
        })
    }

    fn list_records(&self) -> Vec<RawDisplayRecord> {
        let mut records: Vec<RawDisplayRecord> = self
            .handles
            .iter()
            .map(|handle| DisplayRecord::from_display(&handle.info).into_wire())
            .collect();

        records.extend(
            self.unsupported
                .iter()
                .map(|info| DisplayRecord::from_display(info).into_wire()),
        );

        records
    }

    fn handle_apply(
        &self,
        feature_raw: u8,
        is_relative: bool,
        value: i32,
        selectors: &[String],
        fast: bool,
        verbose: bool,
    ) -> Result<Vec<(String, bool, String)>> {
        let max_absolute = if feature_raw == FEATURE_COMBINED {
            i32::from(MAX_COMBINED_ABSOLUTE)
        } else {
            i32::from(MAX_STANDARD_ABSOLUTE)
        };
        let max_relative = if feature_raw == FEATURE_COMBINED {
            MAX_COMBINED_RELATIVE
        } else {
            MAX_STANDARD_RELATIVE
        };

        let change = if is_relative {
            ensure!(
                (-max_relative..=max_relative).contains(&value),
                "relative step must be between -{max_relative} and {max_relative}"
            );
            ValueChange::Relative(value)
        } else {
            ensure!(
                (0..=max_absolute).contains(&value),
                "absolute value must be between 0 and {max_absolute}"
            );
            let absolute = u8::try_from(value).expect("value validated to fit in u8");
            ValueChange::Absolute(absolute)
        };

        if feature_raw == FEATURE_COMBINED {
            return self.handle_apply_combined(&change, selectors, fast, verbose);
        }

        let feature = feature_raw as FeatureCode;

        let targets = self.select_handles(selectors)?;
        ensure!(!targets.is_empty(), "no displays matched selection");

        let mut responses = Vec::with_capacity(targets.len());
        for handle in targets {
            let (tx, rx) = mpsc::channel();
            handle
                .sender
                .send(WorkerCommand::Apply {
                    feature,
                    change: change.clone(),
                    reply: tx,
                    fast,
                })
                .map_err(|_| {
                    anyhow!(
                        "display worker for {} unreachable",
                        handle.info.friendly_name
                    )
                })?;

            let display_name = handle.info.friendly_name.clone();
            let response = match rx.recv_timeout(REPLY_TIMEOUT) {
                Ok(mut ack) => {
                    let message = if verbose {
                        ack.detail.take().unwrap_or_else(|| ack.message.clone())
                    } else {
                        ack.message.clone()
                    };
                    (ack.display, ack.success, message)
                }
                Err(RecvTimeoutError::Timeout) => (
                    display_name,
                    false,
                    "timed out waiting for response".to_string(),
                ),
                Err(RecvTimeoutError::Disconnected) => {
                    (display_name, false, "worker disconnected".to_string())
                }
            };
            responses.push(response);
        }

        Ok(responses)
    }

    fn handle_apply_combined(
        &self,
        change: &ValueChange,
        selectors: &[String],
        fast: bool,
        verbose: bool,
    ) -> Result<Vec<(String, bool, String)>> {
        let targets = self.select_handles(selectors)?;
        ensure!(!targets.is_empty(), "no displays matched selection");

        let mut responses = Vec::with_capacity(targets.len());
        for handle in targets {
            let (tx, rx) = mpsc::channel();
            handle
                .sender
                .send(WorkerCommand::ApplyCombined {
                    change: change.clone(),
                    reply: tx,
                    fast,
                })
                .map_err(|_| {
                    anyhow!(
                        "display worker for {} unreachable",
                        handle.info.friendly_name
                    )
                })?;

            let display_name = handle.info.friendly_name.clone();
            let response = match rx.recv_timeout(REPLY_TIMEOUT) {
                Ok(mut ack) => {
                    let message = if verbose {
                        ack.detail.take().unwrap_or_else(|| ack.message.clone())
                    } else {
                        ack.message.clone()
                    };
                    (ack.display, ack.success, message)
                }
                Err(RecvTimeoutError::Timeout) => (
                    display_name,
                    false,
                    "timed out waiting for response".to_string(),
                ),
                Err(RecvTimeoutError::Disconnected) => {
                    (display_name, false, "worker disconnected".to_string())
                }
            };
            responses.push(response);
        }

        Ok(responses)
    }

    fn select_handles(&self, selectors: &[String]) -> Result<Vec<&DisplayHandle>> {
        let info_refs: Vec<&DisplayInfo> = self.handles.iter().map(|handle| &handle.info).collect();
        let selected_infos = display::select(&info_refs, selectors)?;

        let mut selected_handles = Vec::with_capacity(selected_infos.len());
        for info in selected_infos {
            let handle = self
                .handles
                .iter()
                .find(|handle| handle.info.index == info.index)
                .expect("display info missing matching handle");
            selected_handles.push(handle);
        }

        Ok(selected_handles)
    }
}

struct DisplayHandle {
    info: DisplayInfo,
    sender: Sender<WorkerCommand>,
}

type RawDisplayRecord = DisplayRecordWire;

struct ApplyAck {
    display: String,
    success: bool,
    message: String,
    detail: Option<String>,
}

enum WorkerCommand {
    Apply {
        feature: FeatureCode,
        change: ValueChange,
        reply: Sender<ApplyAck>,
        fast: bool,
    },
    ApplyCombined {
        change: ValueChange,
        reply: Sender<ApplyAck>,
        fast: bool,
    },
}

fn spawn_display_worker(info: DisplayInfo) -> Result<Sender<WorkerCommand>> {
    let (tx, rx) = mpsc::channel();
    let thread_name = format!(
        "mcng-display-{}",
        info.index
            .map(|idx| idx + 1)
            .expect("supported display missing index")
    );
    thread::Builder::new()
        .name(thread_name)
        .spawn(move || DisplayWorker::new(info, rx).run())
        .context("spawning display worker thread")?;
    Ok(tx)
}

struct DisplayWorker {
    info: DisplayInfo,
    rx: mpsc::Receiver<WorkerCommand>,
    states: HashMap<FeatureCode, FeatureState>,
    ddc: Option<ddc_i2c::I2cDeviceDdc>,
}

impl DisplayWorker {
    fn new(info: DisplayInfo, rx: mpsc::Receiver<WorkerCommand>) -> Self {
        Self {
            info,
            rx,
            states: HashMap::new(),
            ddc: None,
        }
    }

    fn run(&mut self) {
        loop {
            match self.rx.recv_timeout(SMOOTH_INTERVAL) {
                Ok(WorkerCommand::Apply {
                    feature,
                    change,
                    reply,
                    fast,
                }) => {
                    let ack = self.process_apply(feature, &change, fast);
                    let _ = reply.send(ack);
                }
                Ok(WorkerCommand::ApplyCombined {
                    change,
                    reply,
                    fast,
                }) => {
                    let ack = self.process_apply_combined(&change, fast);
                    let _ = reply.send(ack);
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }

            if let Err(err) = self.advance_states() {
                eprintln!("{}: {}", self.info, err);
                self.ddc = None;
            }
        }
    }

    fn process_apply(
        &mut self,
        feature: FeatureCode,
        change: &ValueChange,
        fast: bool,
    ) -> ApplyAck {
        let display_label = self.info.to_string();
        if let Err(err) = self.ensure_ddc() {
            return ApplyAck {
                display: display_label,
                success: false,
                message: err.to_string(),
                detail: None,
            };
        }

        let mut ack = ApplyAck {
            display: display_label,
            success: true,
            message: String::new(),
            detail: None,
        };
        let mut fast_update: Option<(u8, u8, u16, u16)> = None;

        {
            let state = match self.ensure_state(feature) {
                Ok(state) => state,
                Err(err) => {
                    ack.success = false;
                    ack.message = err.to_string();
                    ack.detail = None;
                    return ack;
                }
            };

            let base = if state.current_pct == state.target_pct {
                i32::from(state.current_pct)
            } else {
                i32::from(state.target_pct)
            };
            let goal = change.apply(base).clamp(0, 100);
            let goal = u8::try_from(goal).expect("goal is clamped to 0..=100");

            if fast {
                let prev_target = state.target_pct;
                let prev_current = state.current_pct;
                let prev_raw = state.last_raw_sent;
                state.target_pct = goal;
                state.current_pct = goal;
                let raw = percent_to_raw(goal, state.max_raw);
                if raw != prev_raw {
                    state.last_raw_sent = raw;
                    fast_update = Some((prev_target, prev_current, prev_raw, raw));
                }
                ack.message = goal.to_string();
                let detail = if prev_target == goal {
                    format!("set to {goal}% (fast)")
                } else {
                    format!("set {prev_target}% -> {goal}% (fast)")
                };
                ack.detail = Some(detail);
            } else if goal == state.target_pct {
                ack.message = goal.to_string();
                ack.detail = Some(format!("already targeting {goal}%"));
            } else {
                let from = state.target_pct;
                state.target_pct = goal;
                ack.message = goal.to_string();
                ack.detail = Some(format!("target {from}% -> {goal}%"));
            }
        }

        if let Some((prev_target, prev_current, prev_raw, new_raw)) = fast_update {
            if let Some(ddc) = self.ddc.as_mut() {
                if let Err(err) = ddc.set_vcp_feature(feature, new_raw) {
                    if let Some(state) = self.states.get_mut(&feature) {
                        state.target_pct = prev_target;
                        state.current_pct = prev_current;
                        state.last_raw_sent = prev_raw;
                    }
                    self.ddc = None;
                    ack.success = false;
                    ack.message = format!("writing VCP {feature:02X}: {err}");
                    ack.detail = None;
                    return ack;
                }
            } else {
                if let Some(state) = self.states.get_mut(&feature) {
                    state.target_pct = prev_target;
                    state.current_pct = prev_current;
                    state.last_raw_sent = prev_raw;
                }
                ack.success = false;
                ack.message = "DDC handle unavailable".to_string();
                ack.detail = None;
                return ack;
            }
        }

        ack
    }

    #[allow(clippy::too_many_lines)]
    fn process_apply_combined(&mut self, change: &ValueChange, fast: bool) -> ApplyAck {
        let display_label = self.info.to_string();
        if let Err(err) = self.ensure_ddc() {
            return ApplyAck {
                display: display_label,
                success: false,
                message: err.to_string(),
                detail: None,
            };
        }

        let brightness_feature = VCP_BRIGHTNESS as FeatureCode;
        let contrast_feature = VCP_CONTRAST as FeatureCode;

        let (brightness_base, _) = match self.feature_snapshot(brightness_feature) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                return ApplyAck {
                    display: display_label,
                    success: false,
                    message: err.to_string(),
                    detail: None,
                };
            }
        };
        let (contrast_base, _) = match self.feature_snapshot(contrast_feature) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                return ApplyAck {
                    display: display_label,
                    success: false,
                    message: err.to_string(),
                    detail: None,
                };
            }
        };

        let combined_base = if brightness_base > 0 {
            i32::from(COMBINED_CONTRAST_CAP) + brightness_base
        } else {
            contrast_base.min(i32::from(COMBINED_CONTRAST_CAP))
        };
        let max_combined = i32::from(MAX_COMBINED_ABSOLUTE);
        let combined_base = combined_base.clamp(0, max_combined);
        let goal = change.apply(combined_base).clamp(0, max_combined);

        let contrast_cap_i32 = i32::from(COMBINED_CONTRAST_CAP);

        if goal <= contrast_cap_i32 {
            let desired_contrast = u8::try_from(goal).expect("goal within combined contrast range");

            let brightness_target = self
                .states
                .get(&brightness_feature)
                .map_or(0, |state| state.target_pct);
            if brightness_target != 0 {
                let brightness_change = ValueChange::Absolute(0);
                let brightness_ack =
                    self.process_apply(brightness_feature, &brightness_change, fast);
                if !brightness_ack.success {
                    return ApplyAck {
                        display: display_label,
                        success: false,
                        message: format!("brightness: {}", brightness_ack.message),
                        detail: None,
                    };
                }
            }

            let contrast_target = self
                .states
                .get(&contrast_feature)
                .map_or(0, |state| state.target_pct);
            if contrast_target != desired_contrast {
                let contrast_change = ValueChange::Absolute(desired_contrast);
                let contrast_ack = self.process_apply(contrast_feature, &contrast_change, fast);
                if !contrast_ack.success {
                    return ApplyAck {
                        display: display_label,
                        success: false,
                        message: format!("contrast: {}", contrast_ack.message),
                        detail: None,
                    };
                }
            }
        } else {
            let desired_brightness = u8::try_from(goal - contrast_cap_i32)
                .expect("goal within combined brightness range");
            let brightness_target = self
                .states
                .get(&brightness_feature)
                .map_or(0, |state| state.target_pct);
            if brightness_target != desired_brightness {
                let brightness_change = ValueChange::Absolute(desired_brightness);
                let brightness_ack =
                    self.process_apply(brightness_feature, &brightness_change, fast);
                if !brightness_ack.success {
                    return ApplyAck {
                        display: display_label,
                        success: false,
                        message: format!("brightness: {}", brightness_ack.message),
                        detail: None,
                    };
                }
            }
        }

        let brightness_target = self
            .states
            .get(&brightness_feature)
            .map_or(0, |state| state.target_pct);
        let contrast_target = self
            .states
            .get(&contrast_feature)
            .map_or(0, |state| state.target_pct);
        let combined_target = Self::current_combined_value(brightness_target, contrast_target);

        ApplyAck {
            display: display_label,
            success: true,
            message: combined_target.to_string(),
            detail: Some(if combined_base == combined_target {
                format!(
                    "combined already targeting {combined_target}% (brightness {brightness_target}%, contrast {contrast_target}%)"
                )
            } else if fast {
                format!(
                    "combined set to {combined_target}% (fast; brightness {brightness_target}%, contrast {contrast_target}%)"
                )
            } else {
                format!(
                    "combined target {combined_base}% -> {combined_target}% (brightness {brightness_target}%, contrast {contrast_target}%)"
                )
            }),
        }
    }

    fn feature_snapshot(&mut self, feature: FeatureCode) -> Result<(i32, u8)> {
        let snapshot = {
            let state = self.ensure_state(feature)?;
            let base = if state.current_pct == state.target_pct {
                i32::from(state.current_pct)
            } else {
                i32::from(state.target_pct)
            };
            (base, state.target_pct)
        };
        Ok(snapshot)
    }

    fn current_combined_value(brightness: u8, contrast: u8) -> i32 {
        if brightness == 0 {
            i32::from(contrast.min(COMBINED_CONTRAST_CAP))
        } else {
            i32::from(COMBINED_CONTRAST_CAP) + i32::from(brightness)
        }
    }

    fn ensure_ddc(&mut self) -> Result<()> {
        if self.ddc.is_none() {
            let ddc = ddc_i2c::from_i2c_device(&self.info.devnode)
                .map_err(|err| anyhow!("failed to open {}: {err}", self.info.devnode.display()))?;
            self.ddc = Some(ddc);
        }
        Ok(())
    }

    fn ensure_state(&mut self, feature: FeatureCode) -> Result<&mut FeatureState> {
        let entry = self.states.entry(feature);
        Ok(match entry {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let ddc = self
                    .ddc
                    .as_mut()
                    .ok_or_else(|| anyhow!("DDC handle unavailable"))?;
                let values = ddc
                    .get_vcp_feature(feature)
                    .map_err(|err| anyhow!("reading VCP {feature:02X}: {err}"))?;
                let max = values.maximum();
                ensure!(max != 0, "VCP {feature:02X} reported zero maximum");
                let current = values.value();
                let current_pct = raw_to_percent(current, max).clamp(0, 100);
                let current_pct = u8::try_from(current_pct).expect("percent clamped to 0..=100");
                entry.insert(FeatureState {
                    max_raw: max,
                    current_pct,
                    target_pct: current_pct,
                    last_raw_sent: current,
                })
            }
        })
    }

    fn advance_states(&mut self) -> Result<()> {
        if self.states.is_empty() {
            return Ok(());
        }
        let ddc = if let Some(ddc) = self.ddc.as_mut() {
            ddc
        } else {
            self.ensure_ddc()?;
            self.ddc
                .as_mut()
                .ok_or_else(|| anyhow!("DDC unavailable"))?
        };

        for (&feature, state) in &mut self.states {
            let diff = i16::from(state.target_pct) - i16::from(state.current_pct);
            if diff == 0 {
                continue;
            }

            let abs_diff = diff.unsigned_abs();
            let proportional_step = abs_diff.div_ceil(SMOOTH_STEP_DIVIDER);
            let step = proportional_step.max(SMOOTH_MIN_STEP).min(abs_diff);
            let step_u8 = u8::try_from(step).expect("step bounded by 0..=100");

            match diff.cmp(&0) {
                Ordering::Greater => {
                    state.current_pct = state.current_pct.saturating_add(step_u8);
                }
                Ordering::Less => {
                    state.current_pct = state.current_pct.saturating_sub(step_u8);
                }
                Ordering::Equal => continue,
            }

            let raw = percent_to_raw(state.current_pct, state.max_raw);
            if raw != state.last_raw_sent {
                ddc.set_vcp_feature(feature, raw)
                    .map_err(|err| anyhow!("writing VCP {feature:02X}: {err}"))?;
                state.last_raw_sent = raw;
            }
        }
        Ok(())
    }
}

struct FeatureState {
    max_raw: u16,
    current_pct: u8,
    target_pct: u8,
    last_raw_sent: u16,
}
