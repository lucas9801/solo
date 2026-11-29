use gpui_util::ResultExt;
use itertools::Itertools;
use smallvec::SmallVec;
use std::rc::Rc;
use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::USER_DEFAULT_SCREEN_DPI,
        },
    },
    core::*,
};

use crate::logical_point;
use gpui::{
    Bounds, DevicePixels, DisplayId, Pixels, PlatformDisplay, point, refresh_interval_from_hz, size,
};

#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowsDisplay {
    pub handle: HMONITOR,
    pub display_id: DisplayId,
    scale_factor: f32,
    bounds: Bounds<Pixels>,
    visible_bounds: Bounds<Pixels>,
    physical_bounds: Bounds<DevicePixels>,
    uuid: Uuid,
}

// The `HMONITOR` is thread-safe.
unsafe impl Send for WindowsDisplay {}
unsafe impl Sync for WindowsDisplay {}

impl WindowsDisplay {
    pub(crate) fn new(display_id: DisplayId) -> Option<Self> {
        let handle = HMONITOR(u64::from(display_id) as _);
        let info = get_monitor_info(handle).log_err()?;
        let monitor_size = info.monitorInfo.rcMonitor;
        let work_area = info.monitorInfo.rcWork;
        let uuid = generate_uuid(&info.szDevice);
        let scale_factor = get_scale_factor_for_monitor(handle).log_err()?;
        let physical_size = size(
            (monitor_size.right - monitor_size.left).into(),
            (monitor_size.bottom - monitor_size.top).into(),
        );

        Some(WindowsDisplay {
            handle,
            display_id,
            scale_factor,
            bounds: Bounds {
                origin: logical_point(
                    monitor_size.left as f32,
                    monitor_size.top as f32,
                    scale_factor,
                ),
                size: physical_size.to_pixels(scale_factor),
            },
            visible_bounds: Bounds {
                origin: logical_point(work_area.left as f32, work_area.top as f32, scale_factor),
                size: size(
                    (work_area.right - work_area.left) as f32 / scale_factor,
                    (work_area.bottom - work_area.top) as f32 / scale_factor,
                )
                .map(gpui::px),
            },
            physical_bounds: Bounds {
                origin: point(monitor_size.left.into(), monitor_size.top.into()),
                size: physical_size,
            },
            uuid,
        })
    }

    pub(crate) fn display_id_for_monitor(monitor: HMONITOR) -> DisplayId {
        DisplayId::new(monitor.0 as u64)
    }

    pub fn primary_monitor() -> Option<Self> {
        // https://devblogs.microsoft.com/oldnewthing/20070809-00/?p=25643
        const POINT_ZERO: POINT = POINT { x: 0, y: 0 };
        let monitor = unsafe { MonitorFromPoint(POINT_ZERO, MONITOR_DEFAULTTOPRIMARY) };
        if monitor.is_invalid() {
            log::error!(
                "can not find the primary monitor: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        WindowsDisplay::new(Self::display_id_for_monitor(monitor))
    }

    /// The DPI scale factor of this monitor, independent of whatever monitor
    /// a not-yet-positioned window currently happens to be on.
    pub(crate) fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// Check if the center point of given bounds is inside this monitor
    pub fn check_given_bounds(&self, bounds: Bounds<Pixels>) -> bool {
        let center = bounds.center();
        let center = POINT {
            x: (center.x.as_f32() * self.scale_factor) as i32,
            y: (center.y.as_f32() * self.scale_factor) as i32,
        };
        let monitor = unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONULL) };
        if monitor.is_invalid() {
            false
        } else {
            let Some(display) = WindowsDisplay::new(Self::display_id_for_monitor(monitor)) else {
                return false;
            };
            display.uuid == self.uuid
        }
    }

    pub fn displays() -> Vec<Rc<dyn PlatformDisplay>> {
        available_monitors()
            .into_iter()
            .filter_map(|handle| {
                Some(
                    Rc::new(WindowsDisplay::new(Self::display_id_for_monitor(handle))?)
                        as Rc<dyn PlatformDisplay>,
                )
            })
            .collect()
    }

    pub fn physical_bounds(&self) -> Bounds<DevicePixels> {
        self.physical_bounds
    }
}

impl PlatformDisplay for WindowsDisplay {
    fn id(&self) -> DisplayId {
        self.display_id
    }

    fn uuid(&self) -> anyhow::Result<Uuid> {
        Ok(self.uuid)
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    fn visible_bounds(&self) -> Bounds<Pixels> {
        self.visible_bounds
    }

    fn refresh_interval(&self) -> Option<std::time::Duration> {
        get_monitor_info(self.handle)
            .log_err()
            .and_then(|info| refresh_interval_for_device(&info.szDevice))
    }
}

/// The refresh rate of the monitor's current mode. With variable refresh
/// rate, the mode's rate is the maximum.
fn refresh_interval_for_device(device_name: &[u16; 32]) -> Option<std::time::Duration> {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `device_name` is the null-terminated `szDevice` from
    // `GetMonitorInfoW`, and `mode.dmSize` is initialized.
    let found = unsafe {
        EnumDisplaySettingsW(
            PCWSTR(device_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
    };
    if !found.as_bool() {
        return None;
    }
    // 0 and 1 mean the hardware's default rate, which isn't reported.
    if mode.dmDisplayFrequency <= 1 {
        return None;
    }
    refresh_interval_from_hz(f64::from(mode.dmDisplayFrequency))
}

fn available_monitors() -> SmallVec<[HMONITOR; 4]> {
    let mut monitors: SmallVec<[HMONITOR; 4]> = SmallVec::new();
    unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(monitor_enum_proc),
            LPARAM(&mut monitors as *mut _ as _),
        )
        .ok()
        .log_err();
    }
    monitors
}

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _place: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let monitors = data.0 as *mut SmallVec<[HMONITOR; 4]>;
    unsafe { (*monitors).push(hmonitor) };
    BOOL(1)
}

fn get_monitor_info(hmonitor: HMONITOR) -> anyhow::Result<MONITORINFOEXW> {
    let mut monitor_info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    monitor_info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let status = unsafe {
        GetMonitorInfoW(
            hmonitor,
            &mut monitor_info as *mut MONITORINFOEXW as *mut MONITORINFO,
        )
    };
    if status.as_bool() {
        Ok(monitor_info)
    } else {
        Err(anyhow::anyhow!(std::io::Error::last_os_error()))
    }
}

fn generate_uuid(device_name: &[u16]) -> Uuid {
    let name = device_name
        .iter()
        .flat_map(|&a| a.to_be_bytes())
        .collect_vec();
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, &name)
}

/// `SOLO_SCALE_FACTOR=2` makes every window render at 200 % whatever the
/// monitor's scale is, so screenshots of a 200 % display can be taken on a
/// 100 % one. Unset or invalid, the monitor's own scale applies.
///
/// SOLO: meant for screenshots (the README's hero image), not for users.
/// As an environment variable it's inherited by the processes Solo starts,
/// such as a second Solo opened from its terminal.
pub(crate) fn scale_factor_override() -> Option<f32> {
    static OVERRIDE: std::sync::LazyLock<Option<f32>> = std::sync::LazyLock::new(|| {
        parse_scale_factor_override(std::env::var("SOLO_SCALE_FACTOR").ok().as_deref())
    });
    *OVERRIDE
}

fn parse_scale_factor_override(value: Option<&str>) -> Option<f32> {
    let factor = value?.trim().parse::<f32>().ok()?;
    (factor.is_finite() && (0.5..=8.0).contains(&factor)).then_some(factor)
}

fn get_scale_factor_for_monitor(monitor: HMONITOR) -> Result<f32> {
    if let Some(factor) = scale_factor_override() {
        return Ok(factor);
    }
    let mut dpi_x = 0;
    let mut dpi_y = 0;
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }?;
    assert_eq!(dpi_x, dpi_y);
    Ok(dpi_x as f32 / USER_DEFAULT_SCREEN_DPI as f32)
}

#[cfg(test)]
mod tests {
    use super::parse_scale_factor_override;

    #[test]
    fn scale_factor_override_is_off_unless_valid() {
        assert_eq!(parse_scale_factor_override(None), None);
        assert_eq!(parse_scale_factor_override(Some("")), None);
        assert_eq!(parse_scale_factor_override(Some("abc")), None);
        assert_eq!(parse_scale_factor_override(Some("NaN")), None);
        assert_eq!(parse_scale_factor_override(Some("0")), None);
        assert_eq!(parse_scale_factor_override(Some("-2")), None);
        assert_eq!(parse_scale_factor_override(Some("100")), None);
        assert_eq!(parse_scale_factor_override(Some("2")), Some(2.0));
        assert_eq!(parse_scale_factor_override(Some(" 1.5 ")), Some(1.5));
    }
}
