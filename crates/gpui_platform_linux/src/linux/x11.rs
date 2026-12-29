mod client;
mod clipboard;
mod compound_text;
mod cpu_surface;
mod display;
#[cfg(test)]
mod display_tests;
mod event;
mod file_drag;
mod ime_text;
mod input_order;
mod screen_cover;
mod window;
mod xim_handler;
mod xim_messages;
pub(crate) use screen_cover::follow_lockers;

pub(crate) use client::*;
pub(crate) use clipboard::wait_for_clipboard_handovers;
pub(crate) use compound_text::rewrite_message;
pub(crate) use display::*;
pub(crate) use event::*;
#[cfg(test)]
pub(crate) use input_order::{
    ANSWER_LIMIT, HANG_LIMIT, WAITING_HANG_LIMIT, answer_limit_for_tests,
};
pub(crate) use window::*;
pub(crate) use xim_handler::*;

#[cfg(test)]
mod surface_tests;
