use std::path::PathBuf;

use anyhow::{Context as _, Result};
use gpui::{PlatformTextSystem, RenderGlyphParams, SharedString, point, px};
use smallvec::smallvec;
use windows::Win32::{
    Foundation::RPC_E_CHANGED_MODE,
    System::Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED},
};

use crate::{
    destination_list::update_jump_list,
    direct_write::DirectWriteTextSystem,
    system_notifications::ActiveToastTracker,
    util::ComApartment,
};

#[test]
fn jump_list_initializes_com_on_fresh_thread() -> Result<()> {
    let _serialized = crate::WindowsPlatform::lock_desktop_for_test();
    std::thread::spawn(|| -> Result<()> {
        update_jump_list(&[], &[])?;
        update_jump_list(
            &[smallvec![PathBuf::from(r"C:\App Data")]],
            &[SharedString::from("New Window")],
        )?;
        let _mta = ComApartment::new(COINIT_MULTITHREADED)?;
        Ok(())
    })
    .join()
    .expect("jump list worker thread panicked")?;
    Ok(())
}

#[test]
fn jump_list_succeeds_with_existing_mta_apartment() -> Result<()> {
    let _serialized = crate::WindowsPlatform::lock_desktop_for_test();
    std::thread::spawn(|| -> Result<()> {
        let _com = ComApartment::new(COINIT_MULTITHREADED)?;
        update_jump_list(
            &[smallvec![PathBuf::from(r"C:\App Data")]],
            &[SharedString::from("New Window")],
        )?;
        let err = ComApartment::new(COINIT_APARTMENTTHREADED)
            .err()
            .expect("existing MTA apartment should remain initialized");
        assert_eq!(err.code(), RPC_E_CHANGED_MODE);
        Ok(())
    })
    .join()
    .expect("jump list MTA thread panicked")?;
    Ok(())
}

#[test]
fn active_toast_tracker_releases_matching_and_ignores_stale_generations() {
    let mut tracker = ActiveToastTracker::default();
    let tag_a = SharedString::from("chat-1");
    let tag_b = SharedString::from("chat-2");

    let gen_a1 = tracker.record(tag_a.clone());
    let gen_b1 = tracker.record(tag_b.clone());
    assert_eq!(tracker.len(), 2);

    let gen_a2 = tracker.record(tag_a.clone());
    assert_ne!(gen_a1, gen_a2);
    assert_eq!(tracker.len(), 2);

    assert!(!tracker.release(&tag_a, gen_a1));
    assert_eq!(tracker.len(), 2);

    assert!(tracker.release(&tag_a, gen_a2));
    assert_eq!(tracker.len(), 1);

    assert!(!tracker.release(&tag_a, gen_a2));
    assert_eq!(tracker.len(), 1);

    tracker.dismiss(&tag_b);
    assert_eq!(tracker.len(), 0);
    assert!(!tracker.release(&tag_b, gen_b1));
}

#[test]
fn emoji_subpixel_rendering_uses_grayscale_monochrome_fallback() -> Result<()> {
    let system = DirectWriteTextSystem::new()?;
    let font_id = system.font_id(&gpui::font("Segoe UI"))?;
    let grayscale = RenderGlyphParams {
        font_id,
        glyph_id: system
            .glyph_for_char(font_id, 'W')
            .context("missing W glyph in Segoe UI")?,
        font_size: px(17.),
        scale_factor: 1.5,
        subpixel_variant: point(1, 0),
        is_emoji: true,
        subpixel_rendering: false,
        dilation: 0,
    };
    let subpixel = RenderGlyphParams {
        subpixel_rendering: true,
        ..grayscale.clone()
    };
    let expected_bounds = system.glyph_raster_bounds(&grayscale)?;
    let actual_bounds = system.glyph_raster_bounds(&subpixel)?;
    assert!(!expected_bounds.is_empty());
    assert_eq!(actual_bounds, expected_bounds);

    let expected = system.rasterize_glyph(&grayscale, expected_bounds)?;
    let actual = system.rasterize_glyph(&subpixel, actual_bounds)?;
    assert_eq!(actual.0, expected.0);
    assert_eq!(
        actual.1.len(),
        (actual.0.width.0 * actual.0.height.0 * 4) as usize
    );
    assert_eq!(actual.1, expected.1);
    Ok(())
}

#[test]
fn emoji_subpixel_rendering_matches_grayscale_for_color_emoji() -> Result<()> {
    let system = DirectWriteTextSystem::new()?;
    let font_id = system.font_id(&gpui::font("Segoe UI Emoji"))?;
    let grayscale = RenderGlyphParams {
        font_id,
        glyph_id: system
            .glyph_for_char(font_id, '😀')
            .context("missing emoji glyph in Segoe UI Emoji")?,
        font_size: px(18.),
        scale_factor: 1.5,
        subpixel_variant: point(0, 0),
        is_emoji: true,
        subpixel_rendering: false,
        dilation: 0,
    };
    let subpixel = RenderGlyphParams {
        subpixel_rendering: true,
        ..grayscale.clone()
    };
    let expected_bounds = system.glyph_raster_bounds(&grayscale)?;
    let actual_bounds = system.glyph_raster_bounds(&subpixel)?;
    assert!(!expected_bounds.is_empty());
    assert_eq!(actual_bounds, expected_bounds);

    let expected = system.rasterize_glyph(&grayscale, expected_bounds)?;
    let actual = system.rasterize_glyph(&subpixel, actual_bounds)?;
    assert_eq!(actual.0, expected.0);
    assert_eq!(actual.1, expected.1);
    Ok(())
}

#[test]
fn teardown_unwinds_in_com_order_for_every_init_stage() {
    use crate::window::direct_manipulation::{TeardownStep, run_teardown};

    let collect = |handler_cookie: Option<u32>, has_viewport: bool, enabled: bool, activated: bool| {
        let mut steps = Vec::new();
        run_teardown(handler_cookie, has_viewport, enabled, activated, |step| {
            steps.push(step);
        });
        steps
    };

    assert_eq!(collect(None, false, false, false), vec![]);
    assert_eq!(
        collect(None, false, false, true),
        vec![TeardownStep::Deactivate]
    );
    assert_eq!(
        collect(None, true, false, false),
        vec![TeardownStep::Abandon]
    );
    assert_eq!(
        collect(None, true, false, true),
        vec![TeardownStep::Abandon, TeardownStep::Deactivate]
    );
    assert_eq!(
        collect(None, true, true, true),
        vec![
            TeardownStep::Stop,
            TeardownStep::Abandon,
            TeardownStep::Deactivate,
        ]
    );
    assert_eq!(
        collect(Some(42), true, true, true),
        vec![
            TeardownStep::RemoveEventHandler(42),
            TeardownStep::Stop,
            TeardownStep::Abandon,
            TeardownStep::Deactivate,
        ]
    );
}

#[test]
fn transform_reset_clears_state_before_reentrant_ready() {
    crate::window::direct_manipulation::DirectManipulationEventHandler::assert_transform_reset_clears_state();
}
