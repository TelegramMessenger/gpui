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
            WindowsAndMessaging::{EDD_GET_DEVICE_INTERFACE_NAME, USER_DEFAULT_SCREEN_DPI},
        },
    },
    core::*,
};

use crate::util::logical_point;
use gpui::{
    Bounds, DevicePixels, DisplayId, Pixels, PlatformDisplay, point, refresh_interval_from_hz, size,
};

#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowsDisplay {
    pub(crate) handle: HMONITOR,
    display_id: DisplayId,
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
        let path = monitor_device_path(&info.szDevice);
        // Fall back to the name for displays without a monitor device.
        let uuid = generate_uuid(path.as_deref().unwrap_or(&info.szDevice));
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

    pub(crate) fn primary_monitor() -> Option<Self> {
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

    pub(crate) fn dpi(&self) -> u32 {
        (self.scale_factor * USER_DEFAULT_SCREEN_DPI as f32).round() as u32
    }

    /// Check whether Windows would assign the given bounds to this monitor.
    ///
    /// `MonitorFromRect` uses the same largest-intersection rule as
    /// `MonitorFromWindow`, which determines the display of a live window.
    pub(crate) fn check_given_bounds(&self, bounds: Bounds<Pixels>) -> bool {
        let bounds = bounds.to_device_pixels(self.scale_factor);
        let rect = RECT {
            left: bounds.left().0,
            top: bounds.top().0,
            right: bounds.right().0,
            bottom: bounds.bottom().0,
        };
        let monitor = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) };
        !monitor.is_invalid() && Self::display_id_for_monitor(monitor) == self.display_id
    }

    pub(crate) fn displays() -> Vec<Rc<dyn PlatformDisplay>> {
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

    #[cfg(test)]
    pub(crate) fn with_visible_bounds(mut self, bounds: Bounds<Pixels>) -> Self {
        self.visible_bounds = bounds;
        self
    }

    pub(crate) fn physical_bounds(&self) -> Bounds<DevicePixels> {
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

pub(crate) fn available_monitors() -> SmallVec<[HMONITOR; 4]> {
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

pub(crate) fn get_monitor_info(hmonitor: HMONITOR) -> anyhow::Result<MONITORINFOEXW> {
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

/// The device interface path of the monitor that shows a display.
///
/// A name such as `\\.\DISPLAY1` belongs to an output of a graphics adapter and can
/// move to another monitor. This path identifies a monitor on a connector and stays
/// the same across restarts.
fn monitor_device_path(device_name: &[u16; 32]) -> Option<Vec<u16>> {
    (0..)
        .map_while(|index| {
            let mut monitor = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            // SAFETY: `device_name` is the null-terminated `szDevice` from
            // `GetMonitorInfoW`, and `monitor.cb` is initialized.
            unsafe {
                EnumDisplayDevicesW(
                    PCWSTR(device_name.as_ptr()),
                    index,
                    &mut monitor,
                    EDD_GET_DEVICE_INTERFACE_NAME,
                )
            }
            .as_bool()
            .then_some(monitor)
        })
        .filter(|monitor| monitor.StateFlags.contains(DISPLAY_DEVICE_ACTIVE))
        .map(|monitor| {
            let path = monitor.DeviceID.into_iter();
            path.take_while(|&unit| unit != 0).collect_vec()
        })
        .find(|path| !path.is_empty())
}

fn generate_uuid(name: &[u16]) -> Uuid {
    let name = name.iter().flat_map(|&a| a.to_be_bytes()).collect_vec();
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, &name)
}

pub(crate) fn get_scale_factor_for_monitor(monitor: HMONITOR) -> Result<f32> {
    let mut dpi_x = 0;
    let mut dpi_y = 0;
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }?;
    assert_eq!(dpi_x, dpi_y);
    Ok(dpi_x as f32 / USER_DEFAULT_SCREEN_DPI as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_uuids_identify_the_monitor() -> anyhow::Result<()> {
        let mut uuids = Vec::new();
        for display in WindowsDisplay::displays() {
            let uuid = display.uuid()?;
            uuids.push(uuid);

            let monitor = HMONITOR(u64::from(display.id()) as _);
            let device_name = get_monitor_info(monitor)?.szDevice;
            if let Some(path) = monitor_device_path(&device_name) {
                let path = String::from_utf16_lossy(&path);
                assert!(path.starts_with(r"\\?\DISPLAY#"), "{path}");
                assert_ne!(uuid, generate_uuid(&device_name));
            }
        }
        let count = uuids.len();
        uuids.sort();
        uuids.dedup();
        assert_eq!(uuids.len(), count);
        Ok(())
    }
}
