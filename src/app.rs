pub mod cli {
    use clap::{Args, Parser, Subcommand};

    #[derive(Parser, Debug)]
    #[command(author, version, about = "mcng display controller", long_about = None)]
    pub struct Cli {
        #[command(subcommand)]
        pub command: Command,
    }

    #[derive(Subcommand, Debug)]
    pub enum Command {
        /// List detected external displays and their identifiers
        List,
        /// Adjust brightness (0-100 or relative like +10/-5)
        Brightness(SetArgs),
        /// Adjust contrast (0-100 or relative like +10/-5)
        Contrast(SetArgs),
        /// Adjust combined brightness/contrast (0-150 or relative like +10/-5)
        Combined(SetArgs),
        /// Run the background daemon
        Daemon,
    }

    #[derive(Args, Debug)]
    pub struct SetArgs {
        /// Select display(s) by index, id, model or device path. Repeatable.
        #[arg(short = 'd', long = "display", value_name = "DISPLAY", action = clap::ArgAction::Append)]
        pub displays: Vec<String>,
        /// Target value: absolute range depends on command (0-100 or 0-150); accepts +N/-N for relative (defaults to ±5 when no number given)
        #[arg(value_name = "VALUE")]
        pub value: String,
        /// Apply the change immediately without smooth stepping
        #[arg(short = 'f', long = "fast")]
        pub fast: bool,
        /// Show detailed response messages
        #[arg(short = 'v', long = "verbose")]
        pub verbose: bool,
    }
}

pub mod ipc {
    pub const BUS_NAME: &str = "org.mcng.Control";
    pub const OBJECT_PATH: &str = "/org/mcng/Control";
    pub const INTERFACE: &str = "org.mcng.Control";
    pub const METHOD_LIST_DISPLAYS: &str = "ListDisplays";
    pub const METHOD_APPLY_CHANGE: &str = "ApplyChange";
}

pub mod features {
    pub const VCP_BRIGHTNESS: u8 = 0x10;
    pub const VCP_CONTRAST: u8 = 0x12;
    /// Virtual feature for combined brightness/contrast control.
    pub const FEATURE_COMBINED: u8 = 0xFF;

    pub const MAX_STANDARD_ABSOLUTE: u8 = 100;
    pub const MAX_STANDARD_RELATIVE: i32 = 100;

    pub const MAX_COMBINED_ABSOLUTE: u8 = 150;
    pub const MAX_COMBINED_RELATIVE: i32 = 150;

    pub const COMBINED_CONTRAST_CAP: u8 = 50;
}

pub mod value {
    use anyhow::{Context, Result, bail};

    #[derive(Debug, Clone)]
    pub enum ValueChange {
        Absolute(u8),
        Relative(i32),
    }

    impl ValueChange {
        pub fn parse(spec: &str) -> Result<Self> {
            Self::parse_with_max(spec, 100)
        }

        pub fn parse_with_max(spec: &str, max: u8) -> Result<Self> {
            let trimmed = spec.trim();
            if trimmed.is_empty() {
                bail!("value must not be empty");
            }

            if let Some(sign) = trimmed.chars().next() {
                match sign {
                    '+' | '-' => {
                        let rest = &trimmed[1..];
                        let magnitude = if rest.is_empty() {
                            5
                        } else {
                            rest.parse::<i32>().context("invalid relative step")?
                        };
                        ensure_step_range(magnitude.abs(), i32::from(max))?;
                        return Ok(Self::Relative(match sign {
                            '-' => -magnitude,
                            _ => magnitude,
                        }));
                    }
                    _ => {}
                }
            }

            let absolute: u8 = trimmed.parse::<u8>().context("invalid absolute value")?;
            if absolute > max {
                bail!("absolute value must be between 0 and {max}");
            }
            Ok(Self::Absolute(absolute))
        }

        pub fn apply(&self, base: i32) -> i32 {
            match self {
                Self::Absolute(p) => i32::from(*p),
                Self::Relative(delta) => base + delta,
            }
        }
    }

    pub fn percent_to_raw(percent: u8, max: u16) -> u16 {
        let max_u32 = u32::from(max);
        let percent = u32::from(percent);
        let raw = ((percent * max_u32) + 50) / 100;
        let limited = raw.min(max_u32);
        u16::try_from(limited).expect("raw value fits within u16")
    }

    pub fn raw_to_percent(value: u16, max: u16) -> i32 {
        if max == 0 {
            return 0;
        }
        let value = u32::from(value);
        let max = u32::from(max);
        let percent = ((value * 100) + (max / 2)) / max;
        let limited = percent.min(100);
        let limited = u8::try_from(limited).expect("percent is clamped to 0..=100");
        i32::from(limited)
    }

    fn ensure_step_range(step: i32, max: i32) -> Result<()> {
        if !(0..=max).contains(&step) {
            bail!("relative step must be between 0 and {max}");
        }
        Ok(())
    }
}

pub mod record {
    use crate::display::DisplayInfo;

    pub type DisplayRecordWire = (
        i32,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        bool,
        String,
    );

    #[derive(Debug, Clone)]
    pub struct DisplayRecord {
        pub index: Option<u32>,
        pub id: Option<String>,
        pub friendly_name: String,
        pub devnode: String,
        pub sysfs_path: String,
        pub model: Option<String>,
        pub make: Option<String>,
        pub serial: Option<String>,
        pub bus_name: Option<String>,
        pub supported: bool,
        pub unsupported_reason: Option<String>,
    }

    impl DisplayRecord {
        pub fn from_display(info: &DisplayInfo) -> Self {
            Self {
                index: info.index,
                id: info.id.clone(),
                friendly_name: info.friendly_name.clone(),
                devnode: info.devnode.display().to_string(),
                sysfs_path: info.sysfs_path.display().to_string(),
                model: info.model.clone(),
                make: info.make.clone(),
                serial: info.serial.clone(),
                bus_name: info.bus_name.clone(),
                supported: info.supported,
                unsupported_reason: info.unsupported_reason.clone(),
            }
        }

        pub fn into_wire(self) -> DisplayRecordWire {
            (
                option_to_index(self.index),
                self.id.unwrap_or_default(),
                self.friendly_name,
                self.devnode,
                self.sysfs_path,
                self.model.unwrap_or_default(),
                self.make.unwrap_or_default(),
                self.serial.unwrap_or_default(),
                self.bus_name.unwrap_or_default(),
                self.supported,
                self.unsupported_reason.unwrap_or_default(),
            )
        }

        pub fn from_wire(record: DisplayRecordWire) -> Self {
            let (
                index,
                id,
                friendly_name,
                devnode,
                sysfs_path,
                model,
                make,
                serial,
                bus_name,
                supported,
                unsupported_reason,
            ) = record;

            Self {
                index: index_from_wire(index),
                id: empty_to_option(id),
                friendly_name,
                devnode,
                sysfs_path,
                model: empty_to_option(model),
                make: empty_to_option(make),
                serial: empty_to_option(serial),
                bus_name: empty_to_option(bus_name),
                supported,
                unsupported_reason: empty_to_option(unsupported_reason),
            }
        }
    }

    impl From<&DisplayInfo> for DisplayRecordWire {
        fn from(info: &DisplayInfo) -> Self {
            DisplayRecord::from_display(info).into_wire()
        }
    }

    impl From<DisplayRecordWire> for DisplayRecord {
        fn from(record: DisplayRecordWire) -> Self {
            Self::from_wire(record)
        }
    }

    fn empty_to_option(value: String) -> Option<String> {
        if value.is_empty() { None } else { Some(value) }
    }

    fn option_to_index(index: Option<u32>) -> i32 {
        index.map_or(-1, |value| i32::try_from(value).unwrap_or(i32::MAX))
    }

    fn index_from_wire(index: i32) -> Option<u32> {
        if index < 0 {
            None
        } else {
            u32::try_from(index).ok()
        }
    }
}

pub mod client {
    use {
        super::{
            ipc::{BUS_NAME, INTERFACE, METHOD_APPLY_CHANGE, METHOD_LIST_DISPLAYS, OBJECT_PATH},
            record::{DisplayRecord, DisplayRecordWire},
            value::ValueChange,
        },
        anyhow::{Context, Result},
        dbus::blocking::Connection,
        std::time::Duration,
    };

    const DEFAULT_TIMEOUT: Duration = Duration::from_secs(4);

    #[derive(Debug)]
    pub struct ApplyResponse {
        pub display: String,
        pub success: bool,
        pub message: String,
    }

    pub fn list_displays() -> Result<Vec<DisplayRecord>> {
        let conn = Connection::new_session().context("connecting to session bus")?;
        let (records,): (Vec<DisplayRecordWire>,) = conn
            .with_proxy(BUS_NAME, OBJECT_PATH, DEFAULT_TIMEOUT)
            .method_call(INTERFACE, METHOD_LIST_DISPLAYS, ())
            .context("requesting display list from daemon")?;
        Ok(records.into_iter().map(DisplayRecord::from).collect())
    }

    pub fn apply_change(
        feature: u8,
        change: &ValueChange,
        selectors: &[String],
        fast: bool,
        verbose: bool,
    ) -> Result<Vec<ApplyResponse>> {
        let conn = Connection::new_session().context("connecting to session bus")?;
        let (is_relative, value) = match change {
            ValueChange::Absolute(target) => (false, i32::from(*target)),
            ValueChange::Relative(delta) => (true, *delta),
        };
        let (responses,): (Vec<(String, bool, String)>,) = conn
            .with_proxy(BUS_NAME, OBJECT_PATH, DEFAULT_TIMEOUT)
            .method_call(
                INTERFACE,
                METHOD_APPLY_CHANGE,
                (
                    feature,
                    is_relative,
                    value,
                    selectors.to_vec(),
                    fast,
                    verbose,
                ),
            )
            .context("sending change request to daemon")?;
        Ok(responses
            .into_iter()
            .map(|(display, success, message)| ApplyResponse {
                display,
                success,
                message,
            })
            .collect())
    }
}

pub use cli::{Cli, Command, SetArgs};
pub use client::{ApplyResponse, apply_change, list_displays};
pub use features::{
    COMBINED_CONTRAST_CAP, FEATURE_COMBINED, MAX_COMBINED_ABSOLUTE, MAX_COMBINED_RELATIVE,
    MAX_STANDARD_ABSOLUTE, MAX_STANDARD_RELATIVE, VCP_BRIGHTNESS, VCP_CONTRAST,
};
pub use ipc::{BUS_NAME, INTERFACE, METHOD_APPLY_CHANGE, METHOD_LIST_DISPLAYS, OBJECT_PATH};
pub use record::{DisplayRecord, DisplayRecordWire};
pub use value::{ValueChange, percent_to_raw, raw_to_percent};
