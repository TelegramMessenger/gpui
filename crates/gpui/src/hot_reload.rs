use crate::{App, AppContext as _, AsyncApp, Global, Task};
use anyhow::{Context as _, Result};
use async_tungstenite::tungstenite::Message;
use dioxus_devtools_types::DevserverMsg;
use futures::StreamExt;
use std::net::SocketAddr;
use subsecond::JumpTable;

struct HotReload {
    _task: Task<()>,
}

impl Global for HotReload {}

pub(crate) fn init(cx: &mut App) {
    if cx.has_global::<HotReload>() {
        return;
    }
    let (Some(address), Some(endpoint)) = (
        dioxus_cli_config::devserver_raw_addr(),
        dioxus_cli_config::devserver_ws_endpoint(),
    ) else {
        log::warn!(
            "GPUI hot reload is enabled, but no dx development server was found. \
             Launch the app with `dx serve --hot-patch` to enable hot reloading."
        );
        return;
    };

    let build_id = dioxus_cli_config::build_id();
    let process_id = std::process::id();
    // Resolve the executable anchor on the foreground thread before any patch can load.
    let reference = subsecond::aslr_reference();
    let endpoint =
        format!("{endpoint}?aslr_reference={reference}&build_id={build_id}&pid={process_id}");
    let (sender, receiver) = async_channel::bounded(16);
    let connection = cx.background_spawn(async move {
        if let Err(error) = receive_patches(address, endpoint, build_id, process_id, sender).await {
            log::error!("GPUI hot reload disconnected: {error:#}. Restart dx serve to reconnect.");
        }
    });
    let task = cx.spawn(async move |cx| {
        let _connection = connection;
        apply_patches(cx, receiver, |table| {
            // Patches are executable code from the developer's trusted dx server. Applying
            // them between foreground updates avoids replacing code during a render.
            match unsafe { subsecond::apply_patch(table) } {
                Ok(()) => {
                    log::info!("GPUI hot reload applied");
                    true
                }
                Err(error) => {
                    log::error!("GPUI hot reload failed: {error}");
                    false
                }
            }
        })
        .await;
    });
    cx.set_global(HotReload { _task: task });
}

async fn apply_patches(
    cx: &AsyncApp,
    receiver: async_channel::Receiver<JumpTable>,
    mut apply_patch: impl FnMut(JumpTable) -> bool,
) {
    while let Ok(table) = receiver.recv().await {
        let queued_count = receiver.len();
        cx.update(|cx| {
            let mut applied = apply_patch(table);
            let queued = std::iter::from_fn(|| receiver.try_recv().ok()).take(queued_count);
            for table in queued {
                applied |= apply_patch(table);
            }
            if applied {
                cx.refresh_windows();
            }
        });
    }
}

async fn receive_patches(
    address: SocketAddr,
    endpoint: String,
    build_id: u64,
    process_id: u32,
    sender: async_channel::Sender<JumpTable>,
) -> Result<()> {
    let stream = async_io::Async::<std::net::TcpStream>::connect(address)
        .await
        .context("connecting to the dx development server")?;
    let (mut websocket, _) = async_tungstenite::client_async(endpoint, stream)
        .await
        .context("opening the dx development websocket")?;
    log::info!("GPUI hot reload connected");

    while let Some(message) = websocket.next().await {
        match message.context("reading the dx development websocket")? {
            Message::Text(text) => {
                let message = serde_json::from_str::<DevserverMsg>(&text)
                    .context("decoding a dx development message")?;
                if let Some(table) = patch_for_process(message, build_id, process_id) {
                    if sender.send(table).await.is_err() {
                        return Ok(());
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    log::info!("GPUI hot reload disconnected");
    Ok(())
}

fn patch_for_process(message: DevserverMsg, build_id: u64, process_id: u32) -> Option<JumpTable> {
    match message {
        DevserverMsg::HotReload(message)
            if message.for_build_id == Some(build_id) && message.for_pid == Some(process_id) =>
        {
            message.jump_table
        }
        DevserverMsg::FullReloadCommand => {
            log::warn!("GPUI hot reload requires a full application restart");
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnyView, Context, Entity, IntoElement, Render, RenderOnce, StyleRefinement, TestAppContext,
        ViewElement, Window, div, prelude::*,
    };
    use dioxus_devtools_types::HotReloadMsg;
    use std::{
        cell::{Cell, RefCell},
        path::Path,
        rc::Rc,
    };

    fn message(build_id: Option<u64>, process_id: Option<u32>) -> DevserverMsg {
        DevserverMsg::HotReload(HotReloadMsg {
            for_build_id: build_id,
            for_pid: process_id,
            jump_table: Some(JumpTable {
                lib: "unused-test-patch".into(),
                map: Default::default(),
                aslr_reference: 0,
                new_base_address: 0,
                ifunc_count: 0,
            }),
            ..Default::default()
        })
    }

    #[test]
    fn receives_only_matching_patches_over_the_websocket() -> Result<()> {
        pollster::block_on(async {
            let listener = async_io::Async::<std::net::TcpListener>::bind(([127, 0, 0, 1], 0))?;
            let address = listener.get_ref().local_addr()?;
            let (sender, receiver) = async_channel::bounded(16);
            let server = async {
                let (stream, _) = listener.accept().await?;
                let mut websocket = async_tungstenite::accept_async(stream).await?;
                for message in [
                    DevserverMsg::HotPatchStart,
                    DevserverMsg::HotReload(HotReloadMsg::default()),
                    message(Some(3), Some(2)),
                    message(Some(1), Some(3)),
                    message(None, Some(2)),
                    message(Some(1), None),
                    message(Some(1), Some(2)),
                ] {
                    websocket
                        .send(Message::Text(serde_json::to_string(&message)?.into()))
                        .await?;
                }
                websocket.close(None).await?;
                anyhow::Ok(())
            };
            futures::try_join!(
                server,
                receive_patches(address, format!("ws://{address}/_dioxus"), 1, 2, sender)
            )?;
            assert_eq!(
                receiver.recv().await?.lib,
                std::path::Path::new("unused-test-patch")
            );
            assert!(receiver.recv().await.is_err());
            Ok(())
        })
    }

    #[gpui::test]
    fn refreshes_once_for_ready_patches(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| crate::EmptyView);
        for (patches, expected_refreshes) in [
            (&["failed", "failed"][..], 0),
            (&["first", "failed", "last"][..], 1),
        ] {
            let updates_before = cx
                .update_window(window.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                    window.invalidator.update_count()
                })
                .unwrap();

            let (sender, receiver) = async_channel::bounded(16);
            for patch in patches {
                let mut table = patch_for_process(message(Some(1), Some(2)), 1, 2).unwrap();
                table.lib = (*patch).into();
                sender.try_send(table).unwrap();
            }
            drop(sender);

            let applied = Rc::new(RefCell::new(Vec::new()));
            let applied_by_task = applied.clone();
            let task = cx.spawn(move |cx| async move {
                apply_patches(&cx, receiver, |table| {
                    let succeeded = table.lib != Path::new("failed");
                    applied_by_task.borrow_mut().push(table.lib);
                    succeeded
                })
                .await;
            });
            cx.run_until_parked();
            drop(task);

            let expected_patches: Vec<_> = patches.iter().map(|path| Path::new(*path)).collect();
            assert_eq!(*applied.borrow(), expected_patches);
            let updates_after = window
                .update(cx, |_, window, _| window.invalidator.update_count())
                .unwrap();
            assert_eq!(updates_after - updates_before, expected_refreshes);
        }
    }

    struct Child {
        count: usize,
        renders: Rc<Cell<usize>>,
    }

    impl Render for Child {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div()
        }
    }

    struct Component(Rc<Cell<usize>>);

    impl RenderOnce for Component {
        fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
            self.0.set(self.0.get() + 1);
            div()
        }
    }

    impl IntoElement for Component {
        type Element = ViewElement<Self>;

        fn into_element(self) -> Self::Element {
            ViewElement::new(self)
        }
    }

    struct Root {
        child: Entity<Child>,
        erased: bool,
        component_renders: Rc<Cell<usize>>,
    }

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let element = div().child(Component(self.component_renders.clone()));
            if self.erased {
                element.child(AnyView::from(self.child.clone()).cached(StyleRefinement::default()))
            } else {
                element.child(self.child.clone().cached(StyleRefinement::default()))
            }
        }
    }

    #[gpui::test]
    fn refresh_renders_cached_views_without_recreating_state(cx: &mut TestAppContext) {
        for erased in [false, true] {
            let renders = Rc::new(Cell::new(0));
            let component_renders = Rc::new(Cell::new(0));
            let child = cx.new(|_| Child {
                count: 7,
                renders: renders.clone(),
            });
            let window = cx.add_window(|_, _| Root {
                child: child.clone(),
                erased,
                component_renders: component_renders.clone(),
            });
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            let initial_renders = renders.get();
            let initial_component_renders = component_renders.get();
            assert!(initial_renders > 0);
            assert!(initial_component_renders > 0);

            cx.update(|cx| cx.refresh_windows());
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            assert!(renders.get() > initial_renders);
            assert!(component_renders.get() > initial_component_renders);
            assert_eq!(child.read_with(cx, |child, _| child.count), 7);
        }
    }
}
