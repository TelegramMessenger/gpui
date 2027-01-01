use gpui_util::ResultExt;
use itertools::Itertools;
use smallvec::SmallVec;
use std::{rc::Rc, time::Duration};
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

use crate::util::logical_point;
use gpui::{
    Bounds, DevicePixels, DisplayId, Pixels, PlatformDisplay, Size, point,
    refresh_interval_from_hz, size,
};

/// The lowest and highest display scales a Windows window accepts.
pub(crate) const MIN_SCALE_FACTOR: f32 = 0.25;
pub(crate) const MAX_SCALE_FACTOR: f32 = 16.0;
/// The largest window side accepted in device pixels.
pub(crate) const MAX_WINDOW_DIMENSION: i32 = 65_535;

/// Returns `scale` when it is finite and within the usable Windows DPI range.
pub(crate) fn usable_scale_factor(scale: f32) -> Option<f32> {
    (scale.is_finite() && (MIN_SCALE_FACTOR..=MAX_SCALE_FACTOR).contains(&scale)).then_some(scale)
}

/// Converts a single Win32 DPI value into a usable scale factor, rejecting zero and
/// implausible values.
pub(crate) fn scale_factor_from_single_dpi(dpi: u32) -> Option<f32> {
    usable_scale_factor(dpi as f32 / USER_DEFAULT_SCREEN_DPI as f32)
}

/// Returns a device-pixel size when both dimensions lie in `1..=MAX_WINDOW_DIMENSION`.
pub(crate) fn usable_device_size(width: i32, height: i32) -> Option<Size<DevicePixels>> {
    let valid = 1..=MAX_WINDOW_DIMENSION;
    (valid.contains(&width) && valid.contains(&height))
        .then(|| size(DevicePixels(width), DevicePixels(height)))
}

/// Returns the positive `(width, height)` of a Win32 `RECT` when neither side overflows or is
/// empty/inverted.
pub(crate) fn rect_size(rect: RECT) -> Option<(i32, i32)> {
    let width = rect.right.checked_sub(rect.left)?;
    let height = rect.bottom.checked_sub(rect.top)?;
    (width > 0 && height > 0).then_some((width, height))
}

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
        let Some((monitor_w, monitor_h)) = rect_size(monitor_size) else {
            log::warn!("ignoring monitor with empty or inverted bounds: {monitor_size:?}");
            return None;
        };
        let (work_rect, work_w, work_h) = match rect_size(work_area) {
            Some((width, height)) => (work_area, width, height),
            None => {
                log::warn!("monitor reported empty work area; falling back to monitor bounds");
                (monitor_size, monitor_w, monitor_h)
            }
        };
        let uuid = generate_uuid(&info.szDevice);
        let scale_factor = get_scale_factor_for_monitor(handle).log_err()?;
        let physical_size = size(monitor_w.into(), monitor_h.into());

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
                origin: logical_point(work_rect.left as f32, work_rect.top as f32, scale_factor),
                size: size(work_w as f32 / scale_factor, work_h as f32 / scale_factor)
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
        let scale = usable_scale_factor(self.scale_factor).unwrap_or(1.0);
        (scale * USER_DEFAULT_SCREEN_DPI as f32).round() as u32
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

    /// The refresh interval of each display, if Windows reports one.
    pub(crate) fn refresh_intervals() -> SmallVec<[(DisplayId, Option<Duration>); 4]> {
        available_monitors()
            .into_iter()
            .map(|handle| {
                let id = Self::display_id_for_monitor(handle);
                (id, refresh_interval_for_monitor(handle))
            })
            .collect()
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

    fn refresh_interval(&self) -> Option<Duration> {
        refresh_interval_for_monitor(self.handle)
    }
}

fn refresh_interval_for_monitor(monitor: HMONITOR) -> Option<Duration> {
    let info = get_monitor_info(monitor).log_err()?;
    refresh_interval_for_device(&info.szDevice)
}

/// The refresh rate of the monitor's current mode. With variable refresh
/// rate, the mode's rate is the maximum.
fn refresh_interval_for_device(device_name: &[u16; 32]) -> Option<Duration> {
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

fn generate_uuid(device_name: &[u16]) -> Uuid {
    let name = device_name
        .iter()
        .flat_map(|&a| a.to_be_bytes())
        .collect_vec();
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, &name)
}

fn scale_factor_from_dpi(dpi_x: u32, dpi_y: u32) -> f32 {
    let dpi = if dpi_x != dpi_y {
        log::warn!("monitor reported asymmetric DPI ({dpi_x}, {dpi_y})");
        if scale_factor_from_single_dpi(dpi_x).is_some() {
            dpi_x
        } else {
            dpi_y
        }
    } else {
        dpi_x
    };
    match scale_factor_from_single_dpi(dpi) {
        Some(scale) => scale,
        None => {
            log::warn!(
                "monitor reported unusable DPI ({dpi_x}, {dpi_y}); falling back to scale factor 1.0"
            );
            1.0
        }
    }
}

pub(crate) fn get_scale_factor_for_monitor(monitor: HMONITOR) -> Result<f32> {
    let mut dpi_x = 0;
    let mut dpi_y = 0;
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }?;
    Ok(scale_factor_from_dpi(dpi_x, dpi_y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_factor_from_dpi_handles_standard_asymmetric_and_zero() {
        assert_eq!(scale_factor_from_dpi(96, 96), 1.0);
        assert_eq!(scale_factor_from_dpi(144, 144), 1.5);
        assert_eq!(scale_factor_from_dpi(192, 192), 2.0);
        assert_eq!(scale_factor_from_dpi(120, 96), 1.25);
        assert_eq!(scale_factor_from_dpi(0, 144), 1.5);
        assert_eq!(scale_factor_from_dpi(144, 0), 1.5);
        assert_eq!(scale_factor_from_dpi(0, 0), 1.0);
    }

    #[test]
    fn unusable_scales_and_sizes_are_rejected() {
        for scale in [0.25, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 16.0] {
            assert_eq!(usable_scale_factor(scale), Some(scale));
        }
        for scale in [
            0.0,
            -1.0,
            0.24,
            16.01,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            assert_eq!(usable_scale_factor(scale), None);
        }

        assert_eq!(scale_factor_from_dpi(24, 24), 0.25);
        assert_eq!(scale_factor_from_dpi(23, 23), 1.0);
        assert_eq!(scale_factor_from_dpi(1536, 1536), 16.0);
        assert_eq!(scale_factor_from_dpi(1537, 1537), 1.0);
        assert_eq!(scale_factor_from_dpi(100_000, 100_000), 1.0);
        assert_eq!(scale_factor_from_dpi(100_000, 144), 1.5);

        assert_eq!(
            usable_device_size(1, 1),
            Some(size(DevicePixels(1), DevicePixels(1)))
        );
        assert_eq!(
            usable_device_size(MAX_WINDOW_DIMENSION, MAX_WINDOW_DIMENSION),
            Some(size(
                DevicePixels(MAX_WINDOW_DIMENSION),
                DevicePixels(MAX_WINDOW_DIMENSION),
            ))
        );
        for (w, h) in [
            (0, 100),
            (100, 0),
            (-5, 100),
            (100, -5),
            (MAX_WINDOW_DIMENSION + 1, 100),
            (100, MAX_WINDOW_DIMENSION + 1),
        ] {
            assert_eq!(usable_device_size(w, h), None);
        }

        assert_eq!(
            rect_size(RECT {
                left: 10,
                top: 20,
                right: 110,
                bottom: 220,
            }),
            Some((100, 200))
        );
        for bad in [
            RECT {
                left: 10,
                top: 20,
                right: 10,
                bottom: 220,
            },
            RECT {
                left: 50,
                top: 20,
                right: 10,
                bottom: 220,
            },
            RECT {
                left: i32::MIN,
                top: 0,
                right: i32::MAX,
                bottom: 100,
            },
        ] {
            assert_eq!(rect_size(bad), None);
        }
    }
}
