use {
    anyhow::{Context, Result, bail},
    ddc::Edid,
    ddc_i2c::I2cDdc,
    i2c_linux::Enumerator,
    libdisplay_info::{
        edid::{DisplayDescriptorTag, Edid as ParsedEdid},
        info::Info,
    },
    std::{
        fmt,
        os::unix::ffi::OsStrExt,
        path::{Path, PathBuf},
    },
};

const SKIP_PREFIXES: &[&str] = &["SMBus", "soc:i2cdsi", "smu", "mac-io", "u4"];

#[derive(Clone)]
pub struct DisplayInfo {
    pub index: Option<u32>,
    pub id: Option<String>,
    pub devnode: PathBuf,
    pub sysfs_path: PathBuf,
    pub bus_name: Option<String>,
    pub friendly_name: String,
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub supported: bool,
    pub unsupported_reason: Option<String>,
}

impl fmt::Display for DisplayInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = self
            .index
            .map_or_else(|| "#?".to_string(), |idx| format!("#{}", idx + 1));
        write!(
            f,
            "{label} {} ({})",
            self.friendly_name,
            self.devnode.display()
        )
    }
}

pub fn discover() -> Result<Vec<DisplayInfo>> {
    let enumerator = Enumerator::new().context("initialising i2c enumerator")?;
    let mut displays = Vec::new();
    let mut next_supported_index: u32 = 0;

    for (i2c, device) in enumerator {
        let name_attr = device.attribute_value("name");

        if name_attr.as_ref().is_some_and(|name| {
            name.to_str().map_or_else(
                || {
                    SKIP_PREFIXES
                        .iter()
                        .any(|prefix| name.as_bytes().starts_with(prefix.as_bytes()))
                },
                |raw| SKIP_PREFIXES.iter().any(|prefix| raw.starts_with(prefix)),
            )
        }) {
            continue;
        }

        let Some(devnode) = device.devnode().map(Path::to_path_buf) else {
            continue;
        };

        let sysfs_path = device.syspath().to_path_buf();
        let bus_name = name_attr
            .as_ref()
            .map(|os| os.to_string_lossy().into_owned());

        let mut ddc = I2cDdc::new(i2c);
        let mut edid_buf = [0u8; 256];
        let edid_len = match ddc.read_edid(0, &mut edid_buf) {
            Ok(len) if len >= 128 => len,
            _ => continue,
        };
        drop(ddc);

        let edid = &edid_buf[..edid_len];
        let info_result = Info::parse_edid(edid);
        let (friendly_name, make, model, serial) = info_result.as_ref().map_or_else(
            |_| {
                let fallback = bus_name
                    .as_deref()
                    .map_or_else(|| devnode.display().to_string(), str::to_string);
                (fallback, None, None, None)
            },
            |info| {
                let make = info.make();
                let model = info.model();
                let serial = info.serial();
                let fallback_name = || {
                    bus_name
                        .as_deref()
                        .map_or_else(|| devnode.display().to_string(), str::to_string)
                };
                let friendly =
                    friendly_name(make.as_deref(), model.as_deref()).unwrap_or_else(fallback_name);
                (friendly, make, model, serial)
            },
        );

        let (supported, unsupported_reason) =
            detect_support(info_result.as_ref().ok(), &sysfs_path);
        let index = if supported {
            let idx = next_supported_index;
            next_supported_index = next_supported_index
                .checked_add(1)
                .context("too many displays discovered")?;
            Some(idx)
        } else {
            None
        };
        let id = index.map(|idx| format!("disp{}", idx + 1));

        displays.push(DisplayInfo {
            index,
            id,
            devnode,
            sysfs_path,
            bus_name,
            friendly_name,
            make,
            model,
            serial,
            supported,
            unsupported_reason,
        });
    }

    Ok(displays)
}

fn friendly_name(make: Option<&str>, model: Option<&str>) -> Option<String> {
    match (make, model) {
        (Some(make), Some(model)) if !make.is_empty() && !model.is_empty() => {
            Some(format!("{} {}", make.trim(), model.trim()))
        }
        (Some(make), _) if !make.is_empty() => Some(make.trim().to_string()),
        (_, Some(model)) if !model.is_empty() => Some(model.trim().to_string()),
        _ => None,
    }
}

impl DisplayInfo {
    pub fn matches(&self, raw_query: &str) -> bool {
        let query = raw_query.trim();
        if query.is_empty() {
            return false;
        }

        if let Ok(num) = query.parse::<u32>()
            && let Some(idx) = self.index
        {
            return num > 0 && num - 1 == idx;
        }

        if self
            .id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(query))
            || self.friendly_name.eq_ignore_ascii_case(query)
            || self
                .model
                .as_deref()
                .is_some_and(|model| model.eq_ignore_ascii_case(query))
            || self
                .make
                .as_deref()
                .is_some_and(|make| make.eq_ignore_ascii_case(query))
            || self
                .serial
                .as_deref()
                .is_some_and(|serial| serial.eq_ignore_ascii_case(query))
            || self
                .bus_name
                .as_deref()
                .is_some_and(|bus| bus.eq_ignore_ascii_case(query))
        {
            return true;
        }

        if path_matches(&self.devnode, query) || path_matches(&self.sysfs_path, query) {
            return true;
        }

        false
    }
}

pub fn select<'a>(
    displays: &[&'a DisplayInfo],
    selectors: &[String],
) -> Result<Vec<&'a DisplayInfo>> {
    if selectors.is_empty() || selectors.iter().any(|s| s.eq_ignore_ascii_case("all")) {
        return Ok(displays.to_vec());
    }

    let mut selected: Vec<&DisplayInfo> = Vec::new();

    for selector in selectors {
        let matches: Vec<&DisplayInfo> = displays
            .iter()
            .copied()
            .filter(|display| display.matches(selector))
            .collect();

        match matches.as_slice() {
            [] => bail!("no display matched '{selector}'"),
            [display] => {
                if selected
                    .iter()
                    .all(|existing| existing.index != display.index)
                {
                    selected.push(*display);
                }
            }
            _ => {
                let labels = matches
                    .iter()
                    .map(|display| {
                        format!("{} ({})", display.friendly_name, display.devnode.display())
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!("selector '{selector}' is ambiguous ({labels})");
            }
        }
    }

    Ok(selected)
}

fn path_matches(path: &Path, query: &str) -> bool {
    if path == Path::new(query) {
        return true;
    }

    path.display().to_string().eq_ignore_ascii_case(query)
}

fn detect_support(info: Option<&Info>, sysfs_path: &Path) -> (bool, Option<String>) {
    if drm_connector_name(sysfs_path)
        .as_deref()
        .is_some_and(is_internal_connector)
    {
        return (
            false,
            Some("Laptop display (DDC/CI not supported)".to_string()),
        );
    }

    if let Some(info) = info
        && let Some(edid) = info.edid()
        && is_apparent_laptop(&edid)
    {
        return (
            false,
            Some("Likely laptop display (missing EDID product name/serial)".to_string()),
        );
    }

    (true, None)
}

fn drm_connector_name(sysfs_path: &Path) -> Option<String> {
    sysfs_path
        .iter()
        .filter_map(|component| component.to_str())
        .find(|segment| segment.starts_with("card") && segment.contains('-'))
        .map(str::to_string)
}

fn is_internal_connector(connector: &str) -> bool {
    let lower = connector.to_ascii_lowercase();
    lower.contains("-edp-") || lower.contains("-lvds-") || lower.contains("-dsi-")
}

fn is_apparent_laptop(edid: &ParsedEdid<'_>) -> bool {
    let mut has_model = false;
    let mut has_serial = false;

    for descriptor in edid.display_descriptors() {
        match descriptor.tag() {
            DisplayDescriptorTag::ProductName => {
                has_model = descriptor.string().is_some_and(|s| !s.trim().is_empty());
            }
            DisplayDescriptorTag::ProductSerial => {
                has_serial = descriptor.string().is_some_and(|s| !s.trim().is_empty());
            }
            _ => {}
        }

        if has_model && has_serial {
            break;
        }
    }

    !(has_model || has_serial)
}
