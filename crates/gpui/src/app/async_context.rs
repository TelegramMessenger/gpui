use crate::{
    AnyView, AnyWindowHandle, App, AppAccessError, AppCell, AppContext, ApplicationHandle,
    BackgroundExecutor, Entity, EntityId, EventEmitter, ForegroundExecutor, Global, GlobalContext,
    PromptButton, PromptLevel, Render, Result, Subscription, Task, Window, WindowContext,
    WindowHandle,
};
use anyhow::Context as _;
use derive_more::{Deref, DerefMut};
use futures::Stream;
use futures::channel::oneshot;
use futures::future::FutureExt;
use gpui_scheduler::Cooperative;
use std::{future::Future, rc::Weak, time::Duration};

use super::{Context, WeakEntity};

/// An async-friendly version of [App] with a static lifetime so it can be held across `await` points in async code.
/// You're provided with an instance when calling [App::spawn], and you can also create one with [App::to_async].
///
/// This holds a weak reference. Use [`Self::try_read`] or [`Self::try_update`] if
/// the application may have been released, be shutting down, or already be borrowed.
#[derive(Clone)]
pub struct AsyncApp {
    app: Weak<AppCell>,
    pub(crate) background_executor: BackgroundExecutor,
    pub(crate) foreground_executor: ForegroundExecutor,
}

impl AsyncApp {
    pub(super) fn new(
        app: Weak<AppCell>,
        foreground_executor: ForegroundExecutor,
        background_executor: BackgroundExecutor,
    ) -> Self {
        Self {
            app,
            foreground_executor,
            background_executor,
        }
    }

    fn upgrade(&self) -> Result<ApplicationHandle, AppAccessError> {
        let cell = self.app.upgrade().ok_or(AppAccessError::Released)?;
        Ok(ApplicationHandle { cell })
    }

    pub(crate) fn is_borrowed(&self) -> bool {
        self.app.upgrade().is_some_and(|cell| cell.is_borrowed())
    }

    /// Reads without flushing effects. The closure runs only if the app is available.
    #[track_caller]
    pub fn try_read<R>(&self, read: impl FnOnce(&App) -> R) -> Result<R, AppAccessError> {
        self.upgrade()?.try_read(read)
    }

    /// Updates and flushes effects. The closure runs only if the app is available.
    #[track_caller]
    pub fn try_update<R>(&self, update: impl FnOnce(&mut App) -> R) -> Result<R, AppAccessError> {
        self.upgrade()?.try_update(update)
    }
}

impl AppContext for AsyncApp {
    fn read_app<R>(&self, read: impl FnOnce(&App) -> R) -> R {
        self.try_read(read).unwrap()
    }

    fn update_app<R>(&mut self, update: impl FnOnce(&mut App) -> R) -> R {
        self.update(update)
    }

    #[inline(always)]
    fn update_window<T, F>(&mut self, window: AnyWindowHandle, f: F) -> Result<T>
    where
        F: FnOnce(AnyView, &mut Window, &mut App) -> T,
    {
        self.try_update(|cx| {
            cx.update_window(window, |root, window, cx| {
                if window.is_native_close_requested() {
                    anyhow::bail!("window is closing");
                }
                Ok(f(root, window, cx))
            })
        })??
    }

    #[inline(always)]
    fn with_window<R>(
        &mut self,
        entity_id: EntityId,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Option<R> {
        self.try_update(|cx| {
            cx.with_window(entity_id, |window, cx| {
                if window.is_native_close_requested() {
                    None
                } else {
                    Some(f(window, cx))
                }
            })
        })
        .ok()?
        .flatten()
    }

    #[track_caller]
    fn read_window<T, R>(
        &self,
        window: &WindowHandle<T>,
        read: impl FnOnce(Entity<T>, &App) -> R,
    ) -> Result<R>
    where
        T: 'static,
    {
        self.try_read(|cx| cx.read_window(window, read))?
    }

    #[track_caller]
    fn background_spawn<R>(&self, future: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: Send + 'static,
    {
        self.background_executor.spawn(future)
    }
}

#[cfg(test)]
mod native_close_tests {
    use super::*;
    use crate::{Empty, IntoElement, TestAppContext};

    struct TestView(usize);

    impl Render for TestView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            Empty
        }
    }

    #[gpui::test]
    fn async_update_rejects_a_window_after_native_close(cx: &mut TestAppContext) {
        let closing = cx.add_window(|_, _| TestView(0));
        let remaining = cx.add_window(|_, _| TestView(0));
        let native_window = cx.platform().expect_window(closing.into());
        closing
            .update(cx, |_, window, cx| {
                window.on_window_should_close(cx, |_, _| true);
            })
            .unwrap();
        let mut async_cx = cx.to_async();

        assert!(native_window.simulate_should_close());
        native_window.simulate_close();

        let update = closing.update(&mut async_cx, |view, _, _| view.0 += 1);
        if update.is_err() {
            remaining
                .update(&mut async_cx, |view, _, _| view.0 += 1)
                .unwrap();
        }

        assert_eq!(update.unwrap_err().to_string(), "window is closing");
        assert_eq!(closing.read_with(cx, |view, _| view.0).unwrap(), 0);
        assert_eq!(remaining.read_with(cx, |view, _| view.0).unwrap(), 1);
    }

    #[gpui::test]
    fn cancelled_native_close_preserves_async_updates(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| TestView(0));
        let native_window = cx.platform().expect_window(window.into());
        window
            .update(cx, |_, window, cx| {
                window.on_window_should_close(cx, |_, _| false);
            })
            .unwrap();

        assert!(!native_window.simulate_should_close());
        window
            .update(&mut cx.to_async(), |view, _, _| view.0 += 1)
            .unwrap();
        assert_eq!(window.read_with(cx, |view, _| view.0).unwrap(), 1);
    }

    #[gpui::test]
    fn closing_window_rejects_entity_and_with_window_updates(cx: &mut TestAppContext) {
        let closing = cx.add_window(|_, _| TestView(0));
        let native_window = cx.platform().expect_window(closing.into());
        let entity = closing.entity(cx).unwrap();
        let weak = entity.downgrade();
        closing
            .update(cx, |_, window, cx| {
                window.on_window_should_close(cx, |_, _| true);
            })
            .unwrap();
        let mut async_cx = cx.to_async();
        let mut window_cx = AsyncWindowContext::new_context(async_cx.clone(), closing.into());

        assert!(native_window.simulate_should_close());
        native_window.simulate_close();

        assert_eq!(
            entity
                .update_in(&mut window_cx, |view, _, _| view.0 += 1)
                .unwrap_err()
                .to_string(),
            "window is closing"
        );
        assert!(
            weak.update_in(&mut async_cx, |view, _, _| view.0 += 1)
                .is_err()
        );
        assert_eq!(
            <AsyncApp as AppContext>::with_window(&mut async_cx, entity.entity_id(), |_, _| ()),
            None
        );
        assert_eq!(
            <AsyncWindowContext as AppContext>::with_window(
                &mut window_cx,
                entity.entity_id(),
                |_, _| ()
            ),
            None
        );
        assert_eq!(entity.read_with(cx, |view, _| view.0), 0);
    }

    #[gpui::test]
    fn cancelled_native_close_preserves_entity_and_with_window_updates(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| TestView(0));
        let native_window = cx.platform().expect_window(window.into());
        let entity = window.entity(cx).unwrap();
        let weak = entity.downgrade();
        window
            .update(cx, |_, window, cx| {
                window.on_window_should_close(cx, |_, _| false);
            })
            .unwrap();
        let mut async_cx = cx.to_async();
        let mut window_cx = AsyncWindowContext::new_context(async_cx.clone(), window.into());

        assert!(!native_window.simulate_should_close());
        entity
            .update_in(&mut window_cx, |view, _, _| view.0 += 1)
            .unwrap();
        weak.update_in(&mut async_cx, |view, _, _| view.0 += 1)
            .unwrap();
        <AsyncApp as AppContext>::with_window(&mut async_cx, entity.entity_id(), |_, _| ())
            .unwrap();
        <AsyncWindowContext as AppContext>::with_window(
            &mut window_cx,
            entity.entity_id(),
            |_, _| (),
        )
        .unwrap();
        assert_eq!(window.read_with(cx, |view, _| view.0).unwrap(), 2);
    }
}

impl AsyncApp {
    /// Schedules all windows in the application to be redrawn.
    pub fn refresh(&self) {
        self.update(App::refresh_windows);
    }

    /// Get an executor which can be used to spawn futures in the background.
    pub fn background_executor(&self) -> &BackgroundExecutor {
        &self.background_executor
    }

    /// Whether this app runs on the deterministic test scheduler. See
    /// [`BackgroundExecutor::is_test`].
    pub fn is_test(&self) -> bool {
        self.background_executor.is_test()
    }

    /// Get an executor which can be used to spawn futures in the foreground.
    pub fn foreground_executor(&self) -> &ForegroundExecutor {
        &self.foreground_executor
    }

    /// Lets other foreground work run if this task has already run for at least
    /// `budget` without a break, and continues right away otherwise. See
    /// [`ForegroundExecutor::yield_if_needed`] for what counts towards `budget`.
    ///
    /// ```
    /// use gpui::{App, Task};
    /// use std::time::Duration;
    ///
    /// fn count_words(lines: Vec<String>, cx: &App) -> Task<usize> {
    ///     cx.spawn(async move |cx| {
    ///         let mut words = 0;
    ///         for line in lines {
    ///             cx.yield_if_needed(Duration::from_millis(4)).await;
    ///             words += line.split_whitespace().count();
    ///         }
    ///         words
    ///     })
    /// }
    /// ```
    pub fn yield_if_needed(&self, budget: Duration) -> impl Future<Output = ()> + use<> {
        self.foreground_executor.yield_if_needed(budget)
    }

    /// Wraps `stream` to do [`Self::yield_if_needed`] with `budget` before each item,
    /// so that a loop over a stream that always has one can't block the main thread.
    ///
    /// This only works if the loop `await`s the items, and not for a `select!` over
    /// several wrapped streams. See [`ForegroundExecutor::cooperative`] for what to
    /// do there.
    ///
    /// ```
    /// use futures::{StreamExt as _, channel::mpsc};
    /// use gpui::Context;
    /// use std::time::Duration;
    ///
    /// struct Log {
    ///     lines: Vec<String>,
    /// }
    ///
    /// impl Log {
    ///     fn follow(&mut self, lines: mpsc::UnboundedReceiver<String>, cx: &mut Context<Self>) {
    ///         cx.spawn(async move |this, cx| {
    ///             let mut lines = cx.cooperative(lines, Duration::from_millis(4));
    ///             while let Some(line) = lines.next().await {
    ///                 let updated = this.update(cx, |this, cx| {
    ///                     this.lines.push(line);
    ///                     cx.notify();
    ///                 });
    ///                 if updated.is_err() {
    ///                     break;
    ///                 }
    ///             }
    ///         })
    ///         .detach();
    ///     }
    /// }
    /// ```
    pub fn cooperative<S: Stream + Unpin>(&self, stream: S, budget: Duration) -> Cooperative<S> {
        self.foreground_executor.cooperative(stream, budget)
    }

    /// Invoke the given function in the context of the app, then flush any effects produced during its invocation.
    /// Panics if the app was released, is waiting for quit futures, or is already borrowed.
    #[track_caller]
    #[inline(always)]
    pub fn update<R>(&self, f: impl FnOnce(&mut App) -> R) -> R {
        self.try_update(f).unwrap()
    }

    /// Arrange for the given callback to be invoked whenever the given entity emits an event of a given type.
    /// The callback is provided a handle to the emitting entity and a reference to the emitted event.
    pub fn subscribe<T, Event>(
        &mut self,
        entity: &Entity<T>,
        on_event: impl FnMut(Entity<T>, &Event, &mut App) + 'static,
    ) -> Subscription
    where
        T: 'static + EventEmitter<Event>,
        Event: 'static,
    {
        self.update(|cx| cx.subscribe(entity, on_event))
    }

    /// Open a window with the given options based on the root view returned by the given function.
    /// If the app is unavailable, the returned task fails with an error
    /// that can be downcast to [`AppAccessError`].
    #[track_caller]
    pub fn open_window<V>(
        &self,
        options: crate::WindowOptions,
        build_root_view: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
    ) -> Task<Result<WindowHandle<V>>>
    where
        V: 'static + Render,
    {
        self.try_update(|cx| cx.open_window(options, build_root_view))
            .unwrap_or_else(|error| Task::ready(Err(error.into())))
    }

    /// Schedule a future to be polled in the foreground.
    #[track_caller]
    #[inline(always)]
    pub fn spawn<AsyncFn, R>(&self, f: AsyncFn) -> Task<R>
    where
        AsyncFn: AsyncFnOnce(&mut AsyncApp) -> R + 'static,
        R: 'static,
    {
        let mut cx = self.clone();
        self.foreground_executor
            .spawn_boxed(async move { f(&mut cx).await }.boxed_local())
    }

    /// Determine whether global state of the specified type has been assigned.
    pub fn has_global<G: Global>(&self) -> bool {
        self.read_app(App::has_global::<G>)
    }

    /// Reads the global state of the specified type, passing it to the given callback.
    ///
    /// Panics if no global state of the specified type has been assigned.
    #[inline(always)]
    pub fn read_global<G: Global, R>(&self, read: impl FnOnce(&G, &App) -> R) -> R {
        AppContext::read_global(self, read)
    }

    /// Reads the global state of the specified type, passing it to the given callback.
    ///
    /// Returns `None` if the app is unavailable or the global is not set.
    #[track_caller]
    pub fn try_read_global<G: Global, R>(&self, read: impl FnOnce(&G, &App) -> R) -> Option<R> {
        self.try_read(|app| Some(read(app.try_global()?, app)))
            .ok()?
    }

    /// Reads the global state of the specified type, passing it to the given callback.
    /// A default value is assigned if a global of this type has not yet been assigned.
    #[track_caller]
    pub fn read_default_global<G: Global + Default, R>(
        &self,
        read: impl FnOnce(&G, &App) -> R,
    ) -> R {
        self.upgrade().unwrap().update(|cx| {
            if !cx.has_global::<G>() {
                cx.default_global::<G>();
            }
            read(cx.global(), cx)
        })
    }

    /// A convenience method for [`App::update_global`](GlobalContext::update_global)
    /// for updating the global state of the specified type.
    pub fn update_global<G: Global, R>(&self, update: impl FnOnce(&mut G, &mut App) -> R) -> R {
        self.update(|cx| cx.update_global(update))
    }

    /// Run something using this entity and cx, when the returned struct is dropped.
    /// If the app is being read or updated at that point, it runs from the foreground
    /// executor instead. It doesn't run if the entity was released or the app is quitting.
    pub fn on_drop<T: 'static, Callback: FnOnce(&mut T, &mut Context<T>) + 'static>(
        &self,
        entity: &WeakEntity<T>,
        f: Callback,
    ) -> gpui_util::Deferred<impl FnOnce() + use<T, Callback>> {
        let entity = entity.clone();
        let cx = self.clone();
        gpui_util::defer(move || {
            // Kept outside the update, so that it's still there if the app is borrowed.
            let mut callback = Some(f);
            let result = cx.try_update(|cx| {
                if let Some(callback) = callback.take() {
                    entity.update(cx, callback).ok();
                }
            });
            match result {
                Ok(()) | Err(AppAccessError::Released | AppAccessError::Quitting) => {}
                Err(AppAccessError::Borrowed { .. }) => {
                    let Some(callback) = callback else { return };
                    cx.spawn(async move |cx| {
                        entity.update(cx, callback).ok();
                    })
                    .detach();
                }
            }
        })
    }
}

/// A cloneable, owned handle to the application context,
/// composed with the window associated with the current task.
#[derive(Clone, Deref, DerefMut)]
pub struct AsyncWindowContext {
    #[deref]
    #[deref_mut]
    app: AsyncApp,
    window: AnyWindowHandle,
}

impl AsyncWindowContext {
    pub(crate) fn new_context(app: AsyncApp, window: AnyWindowHandle) -> Self {
        Self { app, window }
    }

    /// Get the handle of the window this context is associated with.
    pub fn window_handle(&self) -> AnyWindowHandle {
        self.window
    }

    /// A convenience method for [`App::update_window`].
    #[inline(always)]
    #[track_caller]
    pub fn update<R>(&mut self, update: impl FnOnce(&mut Window, &mut App) -> R) -> Result<R> {
        self.app
            .update_window(self.window, |_, window, cx| update(window, cx))
    }

    /// A convenience method for [`App::update_window`].
    #[inline(always)]
    #[track_caller]
    pub fn update_root<R>(
        &mut self,
        update: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R> {
        self.app.update_window(self.window, update)
    }

    /// A convenience method for [`Window::on_next_frame`].
    pub fn on_next_frame(&mut self, f: impl FnOnce(&mut Window, &mut App) + 'static) {
        self.app
            .update_window(self.window, |_, window, _| window.on_next_frame(f))
            .ok();
    }

    /// A convenience method for [`App::global`].
    pub fn read_global<G: Global, R>(
        &mut self,
        read: impl FnOnce(&G, &Window, &App) -> R,
    ) -> Result<R> {
        self.app
            .update_window(self.window, |_, window, cx| read(cx.global(), window, cx))
    }

    /// A convenience method for [`App::update_global`](GlobalContext::update_global).
    /// for updating the global state of the specified type.
    pub fn update_global<G, R>(
        &mut self,
        update: impl FnOnce(&mut G, &mut Window, &mut App) -> R,
    ) -> Result<R>
    where
        G: Global,
    {
        self.app.update_window(self.window, |_, window, cx| {
            cx.update_global(|global, cx| update(global, window, cx))
        })
    }

    /// Schedule a future to be executed on the main thread. This is used for collecting
    /// the results of background tasks and updating the UI.
    #[track_caller]
    #[inline(always)]
    pub fn spawn<AsyncFn, R>(&self, f: AsyncFn) -> Task<R>
    where
        AsyncFn: AsyncFnOnce(&mut AsyncWindowContext) -> R + 'static,
        R: 'static,
    {
        let mut cx = self.clone();
        self.foreground_executor
            .spawn_boxed(async move { f(&mut cx).await }.boxed_local())
    }

    /// Present a platform dialog.
    /// The provided message will be presented, along with buttons for each answer.
    /// When a button is clicked, the returned Receiver will receive the index of the clicked button.
    pub fn prompt<T>(
        &mut self,
        level: PromptLevel,
        message: &str,
        detail: Option<&str>,
        answers: &[T],
    ) -> oneshot::Receiver<usize>
    where
        T: Clone + Into<PromptButton>,
    {
        self.app
            .update_window(self.window, |_, window, cx| {
                window.prompt(level, message, detail, answers, cx)
            })
            .unwrap_or_else(|_| oneshot::channel().1)
    }
}

impl AppContext for AsyncWindowContext {
    fn read_app<R>(&self, read: impl FnOnce(&App) -> R) -> R {
        self.app.read_app(read)
    }

    fn update_app<R>(&mut self, update: impl FnOnce(&mut App) -> R) -> R {
        self.app.update(update)
    }

    fn update_for_entity_creation<R>(&mut self, create: impl FnOnce(&mut App) -> R) -> R {
        self.app
            .try_update(|cx| {
                cx.with_creation_window(Some(self.window.window_id()), |_, cx| create(cx))
            })
            .expect("cannot create an entity in an unavailable app")
    }

    #[inline(always)]
    fn update_window<T, F>(&mut self, window: AnyWindowHandle, update: F) -> Result<T>
    where
        F: FnOnce(AnyView, &mut Window, &mut App) -> T,
    {
        self.app.update_window(window, update)
    }

    #[inline(always)]
    fn with_window<R>(
        &mut self,
        entity_id: EntityId,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Option<R> {
        // An entity created outside a window has no current window until it is rendered.
        self.app
            .try_update(|cx| {
                cx.with_window_or(entity_id, self.window.window_id(), |window, cx| {
                    if window.is_native_close_requested() {
                        None
                    } else {
                        Some(f(window, cx))
                    }
                })
            })
            .ok()
            .flatten()
            .flatten()
    }

    #[track_caller]
    fn read_window<T, R>(
        &self,
        window: &WindowHandle<T>,
        read: impl FnOnce(Entity<T>, &App) -> R,
    ) -> Result<R>
    where
        T: 'static,
    {
        self.app.read_window(window, read)
    }

    #[track_caller]
    fn background_spawn<R>(&self, future: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: Send + 'static,
    {
        self.app.background_executor().spawn(future)
    }
}

impl WindowContext for AsyncWindowContext {
    type Result<T> = Result<T>;

    fn window_handle(&self) -> AnyWindowHandle {
        self.window
    }

    fn update_context_window<R>(
        &mut self,
        update: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Result<R> {
        self.update(update)
    }

    fn update_window_entity<T: 'static, R>(
        &mut self,
        view: &Entity<T>,
        update: impl FnOnce(&mut T, &mut Window, &mut Context<T>) -> R,
    ) -> Result<R> {
        let view = view.clone();
        self.app
            .try_update(|cx| {
                // An entity created outside a window has no current window until it is rendered.
                cx.with_window_or(view.entity_id(), self.window.window_id(), |window, app| {
                    if window.is_native_close_requested() {
                        None
                    } else {
                        Some(view.update(app, |entity, cx| update(entity, window, cx)))
                    }
                })
            })?
            .context("entity has no current window")?
            .context("window is closing")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppContext, Empty, IntoElement, TestAppContext};

    struct TestGlobal;
    impl Global for TestGlobal {}

    struct TestView(usize);

    impl Render for TestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            Empty
        }
    }

    #[gpui::test]
    fn async_app_read_globals_can_reenter_shared_borrows(cx: &mut TestAppContext) {
        cx.set_global(TestGlobal);
        let async_app = cx.to_async();
        let entity = cx.new(|_| ());

        cx.read_entity(&entity, |_, _| {
            assert!(async_app.has_global::<TestGlobal>());
            async_app.read_global::<TestGlobal, _>(|_, _| ());
            <AsyncApp as AppContext>::read_global::<TestGlobal, _>(&async_app, |_, _| ());
            assert!(
                async_app
                    .try_read_global::<TestGlobal, _>(|_, _| ())
                    .is_some()
            );
        });

        cx.update(|_| {
            assert!(
                async_app
                    .try_read_global::<TestGlobal, _>(|_, _| ())
                    .is_none()
            );
        });

        let other = cx.new_app();
        let other_async_app = other.to_async();
        drop(other);
        assert!(
            other_async_app
                .try_read_global::<TestGlobal, _>(|_, _| ())
                .is_none()
        );
    }

    #[gpui::test]
    fn async_app_read_window_returns_err_during_mutable_borrow(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| TestView(42));
        let entity = cx.new(|_| ());
        let async_app = cx.to_async();
        let async_window = AsyncWindowContext::new_context(async_app.clone(), window.into());

        cx.read_entity(&entity, |_, _| {
            assert_eq!(
                async_app
                    .read_window(&window, |view, app| view.read(app).0)
                    .unwrap(),
                42
            );
            assert_eq!(
                async_window
                    .read_window(&window, |view, app| view.read(app).0)
                    .unwrap(),
                42
            );
        });

        cx.update(|_| {
            let app_err = async_app
                .read_window(&window, |view, app| view.read(app).0)
                .unwrap_err();
            assert!(
                app_err.to_string().contains("RefCell already borrowed"),
                "{app_err}"
            );

            let window_err = async_window
                .read_window(&window, |view, app| view.read(app).0)
                .unwrap_err();
            assert!(
                window_err.to_string().contains("RefCell already borrowed"),
                "{window_err}"
            );
        });

        let mut other = cx.new_app();
        let other_window = other.add_window(|_, _| TestView(7));
        let other_async_app = other.to_async();
        drop(other);
        assert!(
            other_async_app
                .read_window(&other_window, |view, app| view.read(app).0)
                .is_err()
        );
    }
}
