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
mod window;
mod xim_handler;
mod xim_messages;

pub(crate) use client::*;
pub(crate) use clipboard::wait_for_clipboard_handovers;
pub(crate) use compound_text::rewrite_message;
pub(crate) use display::*;
pub(crate) use event::*;
pub(crate) use window::*;
pub(crate) use xim_handler::*;

#[cfg(test)]
mod surface_tests;
