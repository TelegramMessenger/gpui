//! Render passes that draw only a part of their target.
//!
//! Not in the released wgpu-hal. wgpu has no field for the render area of a pass, and it encodes
//! passes only when a command encoder is finished, so the areas are given around that call.

use alloc::vec::{IntoIter, Vec};
use core::cell::RefCell;

use ash::vk;

use crate::AttachmentOps;

struct Areas {
    label: &'static str,
    left: IntoIter<Option<[u32; 4]>>,
}

std::thread_local! {
    static AREAS: RefCell<Option<Areas>> = const { RefCell::new(None) };
}

struct Restore(Option<Areas>);

impl Drop for Restore {
    fn drop(&mut self) {
        AREAS.set(self.0.take());
    }
}

/// Runs `encode`, in which each render pass named `label` takes the next of `areas`, given as x, y,
/// width and height in pixels of the target. `None` is the whole target.
///
/// A pass keeps the pixels outside its area. Areas that are empty or reach out of the target are
/// ignored, and so are those of passes that clear or resolve a target that is stored.
pub fn with_render_areas<R>(
    label: &'static str,
    areas: Vec<Option<[u32; 4]>>,
    encode: impl FnOnce() -> R,
) -> R {
    let left = areas.into_iter();
    let _restore = Restore(AREAS.replace(Some(Areas { label, left })));
    encode()
}

/// The area wanted for the pass that begins, if it can be limited to one.
pub(super) fn next(
    desc: &crate::RenderPassDescriptor<super::QuerySet, super::TextureView>,
) -> Option<vk::Rect2D> {
    let wanted = AREAS.with_borrow_mut(|areas| {
        let areas = areas.as_mut()?;
        (desc.label == Some(areas.label)).then(|| areas.left.next())?
    })??;
    let keeps_colors = desc.color_attachments.iter().flatten().all(|color| {
        color.resolve_target.is_none()
            && color
                .ops
                .contains(AttachmentOps::LOAD | AttachmentOps::STORE)
    });
    let keeps = |ops: AttachmentOps| {
        ops.contains(AttachmentOps::LOAD) || ops.contains(AttachmentOps::STORE_DISCARD)
    };
    let keeps_depth = desc
        .depth_stencil_attachment
        .as_ref()
        .is_none_or(|depth| keeps(depth.depth_ops) && keeps(depth.stencil_ops));
    if !keeps_colors || !keeps_depth || desc.multiview_mask.is_some() {
        return None;
    }
    valid(wanted, desc.extent)
}

fn valid([x, y, width, height]: [u32; 4], target: wgt::Extent3d) -> Option<vk::Rect2D> {
    let right = x.checked_add(width)?;
    let bottom = y.checked_add(height)?;
    let inside = width > 0 && height > 0 && right <= target.width && bottom <= target.height;
    inside.then(|| rect(x, y, right, bottom))
}

/// Grows `area` to the steps that the device draws render areas in, without leaving the target.
pub(super) fn grown(area: vk::Rect2D, step: vk::Extent2D, target: wgt::Extent3d) -> vk::Rect2D {
    let side = |from: i32, length: u32, step: u32, end: u32| {
        let (from, step) = (from as u32, step.max(1));
        let to = from + length;
        (
            from - from % step,
            to.checked_next_multiple_of(step)
                .map_or(end, |to| to.min(end)),
        )
    };
    let (left, right) = side(area.offset.x, area.extent.width, step.width, target.width);
    let (top, bottom) = side(
        area.offset.y,
        area.extent.height,
        step.height,
        target.height,
    );
    rect(left, top, right, bottom)
}

/// The part of `scissor` in the area of the pass. Vulkan leaves drawing outside it undefined.
pub(super) fn cut(scissor: vk::Rect2D, area: vk::Rect2D) -> vk::Rect2D {
    let ends = |rect: vk::Rect2D| {
        let (x, y) = (rect.offset.x as u32, rect.offset.y as u32);
        (x, y, x + rect.extent.width, y + rect.extent.height)
    };
    let (a, b) = (ends(scissor), ends(area));
    let (left, top) = (a.0.clamp(b.0, b.2), a.1.clamp(b.1, b.3));
    rect(left, top, a.2.clamp(left, b.2), a.3.clamp(top, b.3))
}

fn rect(left: u32, top: u32, right: u32, bottom: u32) -> vk::Rect2D {
    vk::Rect2D {
        offset: vk::Offset2D {
            x: left as i32,
            y: top as i32,
        },
        extent: vk::Extent2D {
            width: right - left,
            height: bottom - top,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: wgt::Extent3d = wgt::Extent3d {
        width: 720,
        height: 1536,
        depth_or_array_layers: 1,
    };

    fn sides(rect: vk::Rect2D) -> [u32; 4] {
        [
            rect.offset.x as u32,
            rect.offset.y as u32,
            rect.extent.width,
            rect.extent.height,
        ]
    }

    #[test]
    fn an_area_that_is_empty_or_leaves_the_target_is_not_used() {
        assert_eq!(
            valid([10, 20, 30, 40], TARGET).map(sides),
            Some([10, 20, 30, 40])
        );
        assert_eq!(
            valid([0, 0, 720, 1536], TARGET).map(sides),
            Some([0, 0, 720, 1536])
        );
        for area in [
            [10, 20, 0, 40],
            [10, 20, 30, 0],
            [700, 0, 21, 10],
            [0, 1530, 10, 7],
            [u32::MAX, 0, 2, 10],
            [0, 1, 10, u32::MAX],
        ] {
            assert!(valid(area, TARGET).is_none(), "{area:?}");
        }
    }

    #[test]
    fn an_area_grows_to_the_steps_of_the_device_and_stays_in_the_target() {
        let grow = |area: [u32; 4], width, height| {
            let area = valid(area, TARGET).unwrap();
            sides(grown(area, vk::Extent2D { width, height }, TARGET))
        };
        assert_eq!(grow([10, 20, 30, 40], 1, 1), [10, 20, 30, 40]);
        assert_eq!(grow([10, 20, 30, 40], 0, 0), [10, 20, 30, 40]);
        assert_eq!(grow([10, 20, 30, 40], 32, 32), [0, 0, 64, 64]);
        assert_eq!(grow([700, 1500, 20, 36], 64, 64), [640, 1472, 80, 64]);
        assert_eq!(
            grow([700, 1500, 20, 36], u32::MAX, u32::MAX),
            [0, 0, 720, 1536]
        );
    }

    #[test]
    fn a_scissor_never_leaves_the_area() {
        let area = rect(100, 200, 300, 400);
        let cut = |x, y, right, bottom| sides(cut(rect(x, y, right, bottom), area));
        assert_eq!(cut(0, 0, 720, 1536), [100, 200, 200, 200]);
        assert_eq!(cut(150, 250, 160, 270), [150, 250, 10, 20]);
        assert_eq!(cut(50, 350, 150, 450), [100, 350, 50, 50]);
        assert_eq!(cut(0, 0, 50, 50)[2..], [0, 0]);
        assert_eq!(cut(500, 500, 600, 600)[2..], [0, 0]);
    }

    #[test]
    fn the_areas_end_with_the_call() {
        with_render_areas("outer", alloc::vec![Some([0, 0, 1, 1])], || {
            with_render_areas("inner", alloc::vec![None], || {
                AREAS.with_borrow(|areas| assert_eq!(areas.as_ref().unwrap().label, "inner"));
            });
            AREAS.with_borrow(|areas| assert_eq!(areas.as_ref().unwrap().label, "outer"));
        });
        AREAS.with_borrow(|areas| assert!(areas.is_none()));
    }
}
