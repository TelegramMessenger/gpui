//! System notifications as Windows toast notifications.
//!
//! Toast calls are cross-process COM calls that can wait on the notification
//! platform. A single task on a dedicated thread in the multithreaded
//! apartment owns the notifier so those waits never block the UI thread, and so COM doesn't
//! dispatch GPUI's window messages while the app is being updated. The task
//! handles commands in order, so a dismissal never overtakes the toast it
//! dismisses.

use gpui_util::collections::FxHashMap;
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::rc::Rc;

use futures::StreamExt as _;
use futures::channel::{mpsc, oneshot};
use gpui::{
    BackgroundExecutor, ForegroundExecutor, SharedString, SystemNotification,
    SystemNotificationResponse, Task,
};
use gpui_util::ResultExt as _;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{
    ToastActivatedEventArgs, ToastDismissedEventArgs, ToastFailedEventArgs, ToastNotification,
    ToastNotificationManager, ToastNotifier,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows::core::{HSTRING, IInspectable, Interface as _, h};

use crate::util::ComApartment;

type ResponseCallback = Rc<RefCell<Option<Box<dyn FnMut(SystemNotificationResponse)>>>>;

pub(crate) struct SystemNotificationState {
    background_executor: BackgroundExecutor,
    /// Started on the first command, so apps that never post a notification
    /// don't get a thread for it.
    toast_commands: Option<mpsc::UnboundedSender<ToastCommand>>,
    response_sender: mpsc::UnboundedSender<SystemNotificationResponse>,
    response_receiver: Option<mpsc::UnboundedReceiver<SystemNotificationResponse>>,
    callback: ResponseCallback,
    _response_task: Option<Task<()>>,
}

enum ToastCommand {
    Show {
        has_package_identity: bool,
        app_identity: Option<(String, String)>,
        notification: SystemNotification,
    },
    Dismiss {
        tag: SharedString,
        dismissed: oneshot::Sender<()>,
    },
    Release {
        tag: SharedString,
        generation: u64,
    },
    Shutdown,
}

struct ActiveToasts<T> {
    next_generation: u64,
    entries: FxHashMap<SharedString, (u64, T)>,
}

impl<T> ActiveToasts<T> {
    fn new() -> Self {
        Self {
            next_generation: 0,
            entries: FxHashMap::default(),
        }
    }

    fn next_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        generation
    }

    fn insert(&mut self, tag: SharedString, generation: u64, value: T) -> Option<T> {
        self.entries
            .insert(tag, (generation, value))
            .map(|(_, previous)| previous)
    }

    fn remove(&mut self, tag: &str) -> Option<T> {
        let removed = self.entries.remove(tag).map(|(_, value)| value);
        if removed.is_some() {
            self.shrink_if_sparse();
        }
        removed
    }

    fn release(&mut self, tag: &str, generation: u64) -> Option<T> {
        if self.entries.get(tag).map(|(stored, _)| *stored) != Some(generation) {
            return None;
        }
        self.remove(tag)
    }

    fn shrink_if_sparse(&mut self) {
        if self.entries.capacity() > 64
            && self.entries.len().saturating_mul(4) < self.entries.capacity()
        {
            self.entries.shrink_to_fit();
        }
    }

    #[cfg(test)]
    fn get(&self, tag: &str) -> Option<&T> {
        self.entries.get(tag).map(|(_, value)| value)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.entries.capacity()
    }
}

struct TrackedToast {
    toast: ToastNotification,
    activated_token: Option<i64>,
    dismissed_token: Option<i64>,
    failed_token: Option<i64>,
}

impl TrackedToast {
    fn new(toast: ToastNotification) -> Self {
        Self {
            toast,
            activated_token: None,
            dismissed_token: None,
            failed_token: None,
        }
    }
}

impl Drop for TrackedToast {
    fn drop(&mut self) {
        if let Some(token) = self.activated_token.take() {
            let _ = self.toast.RemoveActivated(token);
        }
        if let Some(token) = self.dismissed_token.take() {
            let _ = self.toast.RemoveDismissed(token);
        }
        if let Some(token) = self.failed_token.take() {
            let _ = self.toast.RemoveFailed(token);
        }
    }
}

struct Toasts {
    notifier: Option<ToastNotifier>,
    active_toasts: ActiveToasts<TrackedToast>,
    command_sender: mpsc::UnboundedSender<ToastCommand>,
    response_sender: mpsc::UnboundedSender<SystemNotificationResponse>,
}

impl SystemNotificationState {
    pub(crate) fn new(background_executor: BackgroundExecutor) -> Self {
        let (response_sender, response_receiver) = mpsc::unbounded();
        Self {
            background_executor,
            toast_commands: None,
            response_sender,
            response_receiver: Some(response_receiver),
            callback: Rc::new(RefCell::new(None)),
            _response_task: None,
        }
    }

    pub(crate) fn show(
        &mut self,
        has_package_identity: bool,
        app_identity: Option<(String, String)>,
        notification: SystemNotification,
    ) {
        self.send(ToastCommand::Show {
            has_package_identity,
            app_identity,
            notification,
        });
    }

    pub(crate) fn dismiss(&mut self, executor: &ForegroundExecutor, tag: &str) -> Task<()> {
        let (dismissed_sender, dismissed) = oneshot::channel();
        self.send(ToastCommand::Dismiss {
            tag: SharedString::from(tag.to_owned()),
            dismissed: dismissed_sender,
        });
        executor.spawn(async move {
            dismissed.await.ok();
        })
    }

    fn send(&mut self, command: ToastCommand) {
        let commands = self.toast_commands.get_or_insert_with(|| {
            let (commands, pending_commands) = mpsc::unbounded();
            let toasts = Toasts {
                notifier: None,
                active_toasts: ActiveToasts::new(),
                command_sender: commands.clone(),
                response_sender: self.response_sender.clone(),
            };
            // The task ends once this state drops its command sender.
            self.background_executor
                .dedicated()
                .name("system-notifications")
                .spawn(move |_| toasts.run(pending_commands))
                .detach();
            commands
        });
        if let Err(error) = commands.unbounded_send(command) {
            log::error!("system notification task stopped: {error}");
        }
    }

    pub(crate) fn on_response(
        &mut self,
        executor: &ForegroundExecutor,
        callback: Box<dyn FnMut(SystemNotificationResponse)>,
    ) {
        *self.callback.borrow_mut() = Some(callback);

        if let Some(mut receiver) = self.response_receiver.take() {
            let callback = self.callback.clone();
            self._response_task = Some(executor.spawn(async move {
                while let Some(response) = receiver.next().await {
                    // Take the callback out for the call: it may re-enter the
                    // platform (e.g. to dismiss the notification it was told
                    // about) or replace itself.
                    let taken = callback.borrow_mut().take();
                    if let Some(mut taken) = taken {
                        taken(response);
                        callback.borrow_mut().get_or_insert(taken);
                    }
                }
            }));
        }
    }
}

impl Drop for SystemNotificationState {
    fn drop(&mut self) {
        if let Some(commands) = self.toast_commands.take() {
            commands.unbounded_send(ToastCommand::Shutdown).ok();
        }
    }
}

impl Toasts {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<ToastCommand>) {
        let _apartment = match ComApartment::new(COINIT_MULTITHREADED) {
            Ok(apartment) => apartment,
            Err(error) => {
                log::error!("failed to initialize COM for system notifications: {error}");
                return;
            }
        };
        while let Some(command) = commands.next().await {
            match command {
                ToastCommand::Show {
                    has_package_identity,
                    app_identity,
                    notification,
                } => {
                    let app_identity = app_identity
                        .as_ref()
                        .map(|(identifier, name)| (identifier.as_str(), name.as_str()));
                    self.show(has_package_identity, app_identity, notification)
                        .log_err();
                }
                ToastCommand::Dismiss { tag, dismissed } => {
                    self.dismiss(&tag);
                    dismissed.send(()).ok();
                }
                ToastCommand::Release { tag, generation } => {
                    self.active_toasts.release(&tag, generation);
                }
                ToastCommand::Shutdown => break,
            }
        }
        // Release the toasts before COM is uninitialized.
        drop(self);
    }

    fn show(
        &mut self,
        has_package_identity: bool,
        app_identity: Option<(&str, &str)>,
        notification: SystemNotification,
    ) -> windows::core::Result<()> {
        let Some(notifier) = self.notifier(has_package_identity, app_identity)? else {
            return Ok(());
        };

        let document = toast_document(&notification)?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        // Windows caps toast tags at 64 characters (post-Creators Update),
        // so hash the arbitrary GPUI tag down to a fixed-width value.
        let tag = {
            let mut hasher = DefaultHasher::new();
            notification.tag.hash(&mut hasher);
            format!("{:016x}", hasher.finish())
        };
        toast.SetTag(&tag.into())?;

        let mut tracked = TrackedToast::new(toast);
        let generation = self.active_toasts.next_generation();
        let response_sender = self.response_sender.clone();
        let activated_release_sender = self.command_sender.clone();
        let activated_tag = notification.tag.clone();
        tracked.activated_token = Some(tracked.toast.Activated(&TypedEventHandler::<
            ToastNotification,
            IInspectable,
        >::new(
            move |_sender, arguments| {
                let action_id = arguments
                    .as_ref()
                    .and_then(|arguments| arguments.cast::<ToastActivatedEventArgs>().ok())
                    .and_then(|arguments| arguments.Arguments().ok())
                    .filter(|arguments| !arguments.is_empty())
                    .map(|arguments| SharedString::from(arguments.to_string()));
                response_sender
                    .unbounded_send(SystemNotificationResponse {
                        tag: activated_tag.clone(),
                        action_id,
                    })
                    .ok();
                activated_release_sender
                    .unbounded_send(ToastCommand::Release {
                        tag: activated_tag.clone(),
                        generation,
                    })
                    .ok();
                Ok(())
            },
        ))?);

        let dismissed_sender = self.command_sender.clone();
        let dismissed_tag = notification.tag.clone();
        tracked.dismissed_token =
            Some(tracked.toast.Dismissed(&TypedEventHandler::<
                ToastNotification,
                ToastDismissedEventArgs,
            >::new(move |_sender, _arguments| {
                dismissed_sender
                    .unbounded_send(ToastCommand::Release {
                        tag: dismissed_tag.clone(),
                        generation,
                    })
                    .ok();
                Ok(())
            }))?);

        let failed_sender = self.command_sender.clone();
        let failed_tag = notification.tag.clone();
        tracked.failed_token =
            Some(tracked.toast.Failed(&TypedEventHandler::<
                ToastNotification,
                ToastFailedEventArgs,
            >::new(move |_sender, _arguments| {
                failed_sender
                    .unbounded_send(ToastCommand::Release {
                        tag: failed_tag.clone(),
                        generation,
                    })
                    .ok();
                Ok(())
            }))?);

        // Hiding fails for a toast that the user or Windows already removed.
        if let Some(previous) = self.active_toasts.remove(&notification.tag)
            && let Err(error) = notifier.Hide(&previous.toast)
        {
            log::debug!("the replaced system notification is already gone: {error}");
        }
        notifier.Show(&tracked.toast)?;
        self.active_toasts
            .insert(notification.tag, generation, tracked);
        Ok(())
    }

    fn dismiss(&mut self, tag: &str) {
        let Some(tracked) = self.active_toasts.remove(tag) else {
            return;
        };
        let Some(notifier) = &self.notifier else {
            return;
        };
        if let Err(error) = notifier.Hide(&tracked.toast) {
            log::warn!("failed to dismiss system notification: {error}");
        }
    }

    fn notifier(
        &mut self,
        has_package_identity: bool,
        app_identity: Option<(&str, &str)>,
    ) -> windows::core::Result<Option<ToastNotifier>> {
        if let Some(notifier) = &self.notifier {
            return Ok(Some(notifier.clone()));
        }

        let notifier = if has_package_identity {
            ToastNotificationManager::CreateToastNotifier()?
        } else {
            let Some((app_identifier, app_name)) = app_identity else {
                log::warn!(
                    "cannot show a system notification without an app identity; \
                     call `App::set_app_identity` during startup"
                );
                return Ok(None);
            };
            register_app_user_model_id(app_identifier, app_name);
            ToastNotificationManager::CreateToastNotifierWithId(&app_identifier.into())?
        };

        self.notifier = Some(notifier.clone());
        Ok(Some(notifier))
    }
}

fn toast_document(notification: &SystemNotification) -> windows::core::Result<XmlDocument> {
    let document = XmlDocument::new()?;
    let toast = document.CreateElement(h!("toast"))?;
    document.AppendChild(&toast)?;

    let visual = document.CreateElement(h!("visual"))?;
    toast.AppendChild(&visual)?;
    let binding = document.CreateElement(h!("binding"))?;
    binding.SetAttribute(h!("template"), h!("ToastGeneric"))?;
    visual.AppendChild(&binding)?;
    for text in [&notification.title, &notification.body] {
        let element = document.CreateElement(h!("text"))?;
        element.SetInnerText(&xml_text(text))?;
        binding.AppendChild(&element)?;
    }

    if !notification.actions.is_empty() {
        let actions = document.CreateElement(h!("actions"))?;
        toast.AppendChild(&actions)?;
        for action in &notification.actions {
            let action_element = document.CreateElement(h!("action"))?;
            action_element.SetAttribute(h!("content"), &xml_text(&action.label))?;
            action_element.SetAttribute(h!("arguments"), &action.id.as_ref().into())?;
            actions.AppendChild(&action_element)?;
        }
    }

    let audio = document.CreateElement(h!("audio"))?;
    audio.SetAttribute(h!("silent"), h!("true"))?;
    toast.AppendChild(&audio)?;
    Ok(document)
}

/// Drops the characters that XML 1.0 can't represent, even escaped, such as an
/// escape character from terminal output, and cuts text that is far longer than
/// a toast displays. Windows shows no toast at all for a document with one of
/// those characters, or for one larger than 12 KB.
fn xml_text(text: &str) -> HSTRING {
    text.chars()
        .filter(|character| {
            !matches!(
                character,
                '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}'
            )
        })
        // A title and a body this long fit even if every character is escaped.
        .take(1024)
        .collect::<String>()
        .into()
}

/// Registers the app's AUMID so toasts display correctly for an unpackaged app without a Start Menu shortcut.
fn register_app_user_model_id(app_identifier: &str, app_name: &str) {
    let result = windows_registry::CURRENT_USER
        .create(format!(r"Software\Classes\AppUserModelId\{app_identifier}"))
        .and_then(|key| key.set_string("DisplayName", app_name));
    if let Err(error) = result {
        log::warn!("failed to register AppUserModelID; notifications may not display: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::SystemNotificationAction;
    use windows::Data::Xml::Dom::XmlElement;

    fn notification(title: &str, body: &str, label: &str) -> SystemNotification {
        SystemNotification {
            tag: "tag".into(),
            title: title.to_owned().into(),
            body: body.to_owned().into(),
            actions: vec![SystemNotificationAction {
                id: "open".into(),
                label: label.to_owned().into(),
            }],
        }
    }

    fn reparse(document: &XmlDocument) -> XmlDocument {
        let reparsed = XmlDocument::new().unwrap();
        reparsed.LoadXml(&document.GetXml().unwrap()).unwrap();
        reparsed
    }

    fn texts(document: &XmlDocument) -> Vec<String> {
        let elements = document.GetElementsByTagName(h!("text")).unwrap();
        (0..elements.Length().unwrap())
            .map(|index| {
                let element = elements.Item(index).unwrap();
                element.InnerText().unwrap().to_string()
            })
            .collect()
    }

    fn action_label(document: &XmlDocument) -> String {
        let actions = document.GetElementsByTagName(h!("action")).unwrap();
        let action: XmlElement = actions.Item(0).unwrap().cast().unwrap();
        action.GetAttribute(h!("content")).unwrap().to_string()
    }

    #[test]
    fn toast_drops_characters_xml_cannot_hold() {
        let forbidden = (0u8..0x20)
            .map(char::from)
            .filter(|character| !matches!(character, '\t' | '\n' | '\r'))
            .chain(['\u{fffe}', '\u{ffff}']);
        for character in forbidden {
            let text = format!("a{character}b");
            let document = toast_document(&notification(&text, &text, &text))
                .unwrap_or_else(|error| panic!("{character:?}: {error}"));
            let document = reparse(&document);
            assert_eq!(texts(&document), ["ab", "ab"], "{character:?}");
            assert_eq!(action_label(&document), "ab", "{character:?}");
        }
    }

    #[test]
    fn active_toasts_releases_only_matching_generation() {
        let mut active = ActiveToasts::new();
        let first_generation = active.next_generation();
        assert!(
            active
                .insert("a".into(), first_generation, "first")
                .is_none()
        );
        assert_eq!(active.get("a"), Some(&"first"));
        assert_eq!(active.len(), 1);

        let second_generation = active.next_generation();
        assert_ne!(first_generation, second_generation);
        assert_eq!(
            active.insert("a".into(), second_generation, "second"),
            Some("first")
        );
        assert!(active.release("a", first_generation).is_none());
        assert_eq!(active.get("a"), Some(&"second"));
        assert!(active.release("missing", second_generation).is_none());
        assert_eq!(active.release("a", second_generation), Some("second"));
        assert_eq!(active.len(), 0);

        let third_generation = active.next_generation();
        active.insert("b".into(), third_generation, "third");
        assert_eq!(active.remove("b"), Some("third"));
        assert_eq!(active.len(), 0);
        assert!(active.release("b", third_generation).is_none());
    }

    #[test]
    fn active_toasts_shrinks_after_large_burst() {
        let mut active = ActiveToasts::new();
        let mut generations = Vec::new();
        for index in 0..128usize {
            let tag = SharedString::from(format!("tag-{index}"));
            let generation = active.next_generation();
            active.insert(tag.clone(), generation, index);
            generations.push((tag, generation));
        }
        let peak_capacity = active.capacity();
        for (tag, generation) in generations {
            assert!(active.release(&tag, generation).is_some());
        }
        assert_eq!(active.len(), 0);
        assert!(active.capacity() < peak_capacity);
    }

    #[test]
    fn system_notification_state_drop_shuts_down_worker_with_live_sender() {
        let queue =
            crate::dispatcher::ForegroundQueue::new(windows::Win32::Foundation::HWND::default(), 0);
        let mut state = SystemNotificationState::new(queue.executor().background_executor());
        let (commands, pending_commands) = mpsc::unbounded();
        let leaked_sender = commands.clone();
        let (response_sender, _responses) = mpsc::unbounded();
        let toasts = Toasts {
            notifier: None,
            active_toasts: ActiveToasts::new(),
            command_sender: commands.clone(),
            response_sender,
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            futures::executor::block_on(toasts.run(pending_commands));
            done_tx.send(()).ok();
        });
        state.toast_commands = Some(commands);
        drop(state);
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok()
        );
        worker.join().unwrap();
        drop(leaked_sender);
    }

    #[test]
    fn toast_replaces_one_that_is_already_hidden() -> windows::core::Result<()> {
        let _apartment = ComApartment::new(COINIT_MULTITHREADED)?;
        let (commands, _pending_commands) = mpsc::unbounded();
        let (response_sender, _responses) = mpsc::unbounded();
        let mut toasts = Toasts {
            notifier: None,
            active_toasts: ActiveToasts::new(),
            command_sender: commands,
            response_sender,
        };
        let identity = Some(("gpui.tests.notifications", "GPUI tests"));

        toasts.show(false, identity, notification("first", "", "Open"))?;
        let first_generation = toasts.active_toasts.entries["tag"].0;
        // The user or Windows can take a toast away at any time.
        let notifier = toasts.notifier.clone().unwrap();
        notifier.Hide(&toasts.active_toasts.get("tag").unwrap().toast)?;
        toasts.show(false, identity, notification("second", "", "Open"))?;

        assert!(
            toasts
                .active_toasts
                .release("tag", first_generation)
                .is_none()
        );
        assert_eq!(
            texts(&toasts.active_toasts.get("tag").unwrap().toast.Content()?),
            ["second", ""]
        );
        toasts.dismiss("tag");
        assert!(toasts.active_toasts.get("tag").is_none());
        Ok(())
    }

    #[test]
    fn toast_keeps_other_characters() {
        let title = "Tom & <Jerry> \u{1f600}";
        let body = "first\nsecond\tthird \u{7f}\u{fffd}";
        let document = toast_document(&notification(title, body, title)).unwrap();
        let document = reparse(&document);
        assert_eq!(texts(&document), [title, body]);
        assert_eq!(action_label(&document), title);
    }

    #[test]
    fn toast_with_long_text_fits_the_size_windows_accepts() {
        // `&` takes the most bytes in a text element.
        let text = "&".repeat(20_000);
        let document = toast_document(&notification(&text, &text, "Open")).unwrap();
        // Windows refuses a larger document with `WPN_E_NOTIFICATION_SIZE`.
        let size = document.GetXml().unwrap().to_string().len();
        assert!(size <= 12 * 1024, "{size}");
        for shown in texts(&reparse(&document)) {
            assert!(!shown.is_empty() && text.starts_with(&shown));
        }
    }
}
