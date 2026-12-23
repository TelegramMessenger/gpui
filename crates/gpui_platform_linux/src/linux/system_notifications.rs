//! System notifications over the XDG notifications D-Bus interface, via
//! `notify-rust`.

use gpui_util::collections::FxHashMap;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{
    BackgroundExecutor, ForegroundExecutor, SharedString, SystemNotification,
    SystemNotificationResponse, Task,
};
use notify_rust::Hint;
use parking_lot::Mutex;

/// The XDG action key invoked when the user activates the notification body
/// rather than a specific action button.
const DEFAULT_ACTION: &str = "default";

type ResponseCallback = Rc<RefCell<Option<Box<dyn FnMut(SystemNotificationResponse)>>>>;

/// The values given to `App::set_app_identity`.
pub(crate) struct AppIdentity {
    pub(crate) identifier: String,
    pub(crate) name: String,
}

/// What the app posted with one tag.
struct TaggedPosts {
    latest: u64,
    /// The post on screen, and the server's id for it.
    shown: Option<(u64, u32)>,
}

#[derive(Default)]
struct PostedNotifications {
    posts: u64,
    by_tag: FxHashMap<SharedString, TaggedPosts>,
}

impl PostedNotifications {
    /// Numbers a post. Called in the order that the app posts.
    fn begin(&mut self, tag: &SharedString) -> u64 {
        self.posts += 1;
        self.by_tag
            .entry(tag.clone())
            .or_insert(TaggedPosts {
                latest: self.posts,
                shown: None,
            })
            .latest = self.posts;
        self.posts
    }

    /// Whether the app hasn't posted the tag again. The later post can be closed already.
    fn is_latest(&self, tag: &SharedString, post: u64) -> bool {
        self.by_tag
            .get(tag)
            .is_some_and(|posts| posts.latest == post)
    }

    /// The id that a notification with this tag has to replace.
    fn shown_id(&self, tag: &SharedString) -> Option<u32> {
        let (_, id) = self.by_tag.get(tag)?.shown?;
        Some(id)
    }

    fn record(&mut self, tag: &SharedString, post: u64, id: u32) {
        if let Some(posts) = self.by_tag.get_mut(tag) {
            posts.shown = Some((post, id));
        }
    }

    /// Returns whether the post was still on screen, and not replaced by a later one.
    fn finish(&mut self, tag: &SharedString, post: u64) -> bool {
        let Some(posts) = self.by_tag.get_mut(tag) else {
            return false;
        };
        let was_shown = posts.shown.take_if(|(shown, _)| *shown == post).is_some();
        // Keep the tag while a later post is on its way to the server.
        if posts.latest == post {
            match posts.shown {
                // This post failed, so the earlier one stays on screen.
                Some((shown, _)) => posts.latest = shown,
                None => {
                    self.by_tag.remove(tag);
                }
            }
        }
        was_shown
    }
}

pub(crate) struct SystemNotificationState {
    posted: Arc<Mutex<PostedNotifications>>,
    /// Held while a post goes to the server, so that the next one knows its id.
    posting: Arc<Mutex<()>>,
    response_sender: mpsc::UnboundedSender<SystemNotificationResponse>,
    response_receiver: Option<mpsc::UnboundedReceiver<SystemNotificationResponse>>,
    callback: ResponseCallback,
    _response_task: Option<Task<()>>,
}

impl SystemNotificationState {
    pub(crate) fn new() -> Self {
        let (response_sender, response_receiver) = mpsc::unbounded();
        Self {
            posted: Arc::default(),
            posting: Arc::default(),
            response_sender,
            response_receiver: Some(response_receiver),
            callback: Rc::new(RefCell::new(None)),
            _response_task: None,
        }
    }

    pub(crate) fn show(
        &self,
        executor: &BackgroundExecutor,
        app_identity: Option<&AppIdentity>,
        notification: SystemNotification,
    ) {
        let mut built = build_notification(app_identity, &notification);
        let mut action_ids = FxHashMap::default();
        for (index, action) in notification.actions.iter().enumerate() {
            let transport_id = format!("gpui-action-{index}");
            built.action(&transport_id, &dbus_string(&action.label));
            action_ids.insert(transport_id, action.id.clone());
        }

        let sender = self.response_sender.clone();
        let tag = notification.tag.clone();
        let posting = self.posting.clone();
        let posted = self.posted.clone();
        let post = posted.lock().begin(&tag);
        // `show` connects to the session bus and `wait_for_action` blocks
        // until the notification closes, so both run off the UI thread.
        executor
            .dedicated()
            .name("system-notification")
            .spawn(move |_| async move {
                // Without an answer, `show` fails for the same reason and logs it.
                let capabilities = notify_rust::get_capabilities().unwrap_or_default();
                built.body = plain_body(&built.body, &capabilities);
                let posting = posting.lock();
                {
                    let posted = posted.lock();
                    if !posted.is_latest(&tag, post) {
                        return;
                    }
                    if let Some(id) = posted.shown_id(&tag) {
                        built.id(id);
                    }
                }
                let handle = match built.show() {
                    Ok(handle) => handle,
                    Err(error) => {
                        posted.lock().finish(&tag, post);
                        log::warn!("failed to show system notification: {error}");
                        return;
                    }
                };
                posted.lock().record(&tag, post, handle.id());
                drop(posting);
                handle.wait_for_action(|action| {
                    // A replaced notification keeps its waiter, which hears the same id.
                    if !posted.lock().finish(&tag, post) {
                        return;
                    }
                    let action_id = match action {
                        // Sent by `notify-rust` when the notification closes
                        // without being activated.
                        "__closed" => return,
                        transport_id => {
                            let Some(action_id) = response_action_id(transport_id, &action_ids)
                            else {
                                log::warn!(
                                    "system notification returned unknown action {transport_id:?}"
                                );
                                return;
                            };
                            action_id
                        }
                    };
                    sender
                        .unbounded_send(SystemNotificationResponse { tag, action_id })
                        .ok();
                });
            })
            .detach();
    }

    pub(crate) fn dismiss(&self, _tag: &str) {
        // The XDG notifications protocol only allows closing via the
        // server-assigned id on a live handle, which `wait_for_action`
        // consumes; stale notifications simply age out of the shade.
    }

    pub(crate) fn on_response(
        &mut self,
        executor: &ForegroundExecutor,
        callback: Box<dyn FnMut(SystemNotificationResponse)>,
    ) {
        *self.callback.borrow_mut() = Some(callback);

        // Responses arrive from per-notification threads; this task hands
        // them to the registered callback on the main thread.
        if let Some(mut receiver) = self.response_receiver.take() {
            let callback = self.callback.clone();
            self._response_task = Some(executor.spawn(async move {
                while let Some(response) = receiver.next().await {
                    // Take the callback out for the call: it may re-enter the
                    // platform or replace itself.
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

/// Builds everything but the caller's action buttons.
fn build_notification(
    app_identity: Option<&AppIdentity>,
    notification: &SystemNotification,
) -> notify_rust::Notification {
    let mut built = notify_rust::Notification::new();
    if let Some(AppIdentity { identifier, name }) = app_identity {
        built
            .appname(name)
            .hint(Hint::DesktopEntry(identifier.clone()));
    }
    built
        .summary(&dbus_string(&notification.title))
        .body(&dbus_string(&notification.body))
        .action(DEFAULT_ACTION, DEFAULT_ACTION);
    built
}

/// D-Bus strings can't hold NUL bytes.
fn dbus_string(text: &str) -> String {
    text.replace('\0', " ")
}

/// Escapes `body` for servers that read it as markup, so that they show it as written.
/// <https://specifications.freedesktop.org/notification/latest/markup.html>
fn plain_body(body: &str, capabilities: &[String]) -> String {
    if capabilities.iter().any(|name| name == "body-markup") {
        body.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    } else {
        body.to_owned()
    }
}

fn response_action_id(
    transport_id: &str,
    action_ids: &FxHashMap<String, SharedString>,
) -> Option<Option<SharedString>> {
    if transport_id == DEFAULT_ACTION {
        Some(None)
    } else {
        action_ids.get(transport_id).cloned().map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_is_escaped_only_for_servers_that_read_markup() {
        let body = "Tom &amp; Jerry <b>S01</b> <new";
        let plain = "body".to_string();
        let markup = "body-markup".to_string();

        assert_eq!(
            plain_body(body, &[plain.clone(), markup]),
            "Tom &amp;amp; Jerry &lt;b&gt;S01&lt;/b&gt; &lt;new"
        );
        assert_eq!(plain_body(body, &[plain]), body);
    }

    #[test]
    fn a_tag_posted_again_replaces_its_notification() {
        let mut posted = PostedNotifications::default();
        let tag = SharedString::from("chat");

        let first = posted.begin(&tag);
        assert!(posted.is_latest(&tag, first));
        assert_eq!(posted.shown_id(&tag), None);
        posted.record(&tag, first, 7);

        let second = posted.begin(&tag);
        assert_eq!(posted.shown_id(&tag), Some(7));
        posted.record(&tag, second, 7);

        // The first post still waits on the same id, and hears the click on the second.
        assert!(!posted.finish(&tag, first));
        assert!(posted.finish(&tag, second));
        assert_eq!(posted.shown_id(&tag), None);
        assert!(posted.by_tag.is_empty());
    }

    #[test]
    fn a_late_post_does_not_replace_a_newer_one() {
        let mut posted = PostedNotifications::default();
        let tag = SharedString::from("chat");
        let other = SharedString::from("call");

        let first = posted.begin(&tag);
        let second = posted.begin(&tag);
        let unrelated = posted.begin(&other);

        // The thread of the second post gets to the server first.
        assert!(posted.is_latest(&tag, second));
        posted.record(&tag, second, 7);
        assert!(!posted.is_latest(&tag, first));
        assert!(posted.is_latest(&other, unrelated));

        assert!(posted.finish(&tag, second));
        assert!(!posted.is_latest(&tag, first));
    }

    #[test]
    fn notification_text_has_no_nul_bytes() {
        let built = build_notification(
            None,
            &SystemNotification {
                tag: "chat".into(),
                title: "Al\0ice".into(),
                body: "Hel\0lo".into(),
                actions: Vec::new(),
            },
        );
        assert_eq!(
            (built.summary.as_str(), built.body.as_str()),
            ("Al ice", "Hel lo")
        );
    }

    #[test]
    fn notifications_name_the_desktop_entry_of_the_app() {
        let notification = SystemNotification {
            tag: "chat".into(),
            title: "Alice".into(),
            body: "Hello".into(),
            actions: Vec::new(),
        };
        let identity = AppIdentity {
            identifier: "com.example.Chat".to_string(),
            name: "Chat".to_string(),
        };

        let built = build_notification(Some(&identity), &notification);
        assert_eq!(built.appname, "Chat");
        assert_eq!(
            Vec::from_iter(built.hints),
            [Hint::DesktopEntry("com.example.Chat".to_string())]
        );

        let built = build_notification(None, &notification);
        assert!(built.hints.is_empty());
    }

    #[test]
    fn caller_action_ids_do_not_collide_with_transport_action_ids() {
        let action_ids = FxHashMap::from_iter([
            ("gpui-action-0".to_string(), SharedString::from("default")),
            ("gpui-action-1".to_string(), SharedString::from("__closed")),
        ]);

        assert_eq!(response_action_id(DEFAULT_ACTION, &action_ids), Some(None));
        assert_eq!(
            response_action_id("gpui-action-0", &action_ids),
            Some(Some("default".into()))
        );
        assert_eq!(
            response_action_id("gpui-action-1", &action_ids),
            Some(Some("__closed".into()))
        );
        assert_eq!(response_action_id("unknown", &action_ids), None);
    }
}
