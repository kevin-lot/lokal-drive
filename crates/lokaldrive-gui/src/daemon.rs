//! Client of the daemon's D-Bus interface (`me.kevinlot.LokalDrive.Daemon1`).
//! The window follows the signals of the daemon, of the bus and of systemd: it does not poll.

use std::collections::HashMap;

use futures_channel::mpsc;
use futures_util::StreamExt as _;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use lokaldrive_api::BUS_NAME;
use lokaldrive_api::DeletionList;
use lokaldrive_api::FailedItem;
use lokaldrive_api::INTERFACE;
use lokaldrive_api::OBJECT_PATH;
use lokaldrive_api::Prefs;
use lokaldrive_api::Status;
use lokaldrive_api::TrashId;
use lokaldrive_api::TrashItem;
use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;
use lokaldrive_paths::SyncedPath;
use serde::de::DeserializeOwned;

use crate::console::log;

const DBUS: &str = "org.freedesktop.DBus";
const DELETED_PER_CALL: usize = 50;
/// The signals that the window follows.
const SIGNALS: [Signal; 4] = [
    Signal {
        arg0: Some(BUS_NAME),
        interface: DBUS,
        member: "NameOwnerChanged",
        path: "/org/freedesktop/DBus",
        read: owner_changed,
        sender: DBUS,
    },
    Signal {
        arg0: Some("org.freedesktop.systemd1.Unit"),
        interface: "org.freedesktop.DBus.Properties",
        member: "PropertiesChanged",
        path: UNIT_PATH,
        read: unit_changed,
        sender: SYSTEMD,
    },
    Signal {
        arg0: None,
        interface: INTERFACE,
        member: "StatesChanged",
        path: OBJECT_PATH,
        read: states_changed,
        sender: BUS_NAME,
    },
    Signal {
        arg0: None,
        interface: INTERFACE,
        member: "StatusChanged",
        path: OBJECT_PATH,
        read: status_changed,
        sender: BUS_NAME,
    },
];
const SYSTEMD: &str = "org.freedesktop.systemd1";
/// The object of `lokaldrive.service` in the user's systemd.
const UNIT_PATH: &str = "/org/freedesktop/systemd1/unit/lokaldrive_2eservice";

/// Why a call to the daemon fails: the window shows the message.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CallError {
    #[error("{0}")]
    Decode(#[source] serde_json::Error),
    #[error("{0}")]
    Encode(#[source] serde_json::Error),
    /// The daemon or the bus refused the call, or no answer came.
    #[error("{}", readable(.0.message()))]
    Refused(#[source] glib::Error),
    #[error("unexpected reply from the daemon")]
    ReplyType,
}

impl CallError {
    /// Whether no answer came in time.
    fn is_timeout(&self) -> bool {
        return matches!(self, Self::Refused(error) if error.matches(gio::IOErrorEnum::TimedOut));
    }
}

/// A change that the window follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    /// systemd gave up on the service, or waits to restart it after a failure.
    Failed,
    /// The daemon came on the bus (`true`) or left it (`false`).
    Running(bool),
    /// The files whose state changed.
    States(Vec<SyncedPath>),
    /// The new status of the daemon.
    Status(Box<Status>),
}

/// Why the daemon's status is missing.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StatusError {
    /// Running but silent: suspended, or too busy to answer.
    #[error("the daemon does not answer")]
    NotResponding,
    /// Not on the bus, or the reply made no sense.
    #[error(transparent)]
    Stopped(#[from] CallError),
}

impl StatusError {
    fn from_call(error: glib::Error) -> Self {
        if error.matches(gio::IOErrorEnum::TimedOut) {
            return Self::NotResponding;
        }
        return Self::Stopped(CallError::Refused(error));
    }
}

/// What needs the user: shown on top of the status page, and counted on its tab.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Attention {
    pub conflicts: Vec<String>,
    pub deletions_paused: Option<usize>,
    pub deletions_paused_list: Option<DeletionList>,
    pub pin_failures: Vec<FailedItem>,
    pub upload_failures: Vec<FailedItem>,
}

impl Attention {
    /// Number of things to look at.
    #[must_use = "it only counts the items"]
    pub(crate) fn count(&self) -> usize {
        return self
            .conflicts
            .len()
            .saturating_add(usize::from(
                self.deletions_paused.is_some(),
            ))
            .saturating_add(self.pin_failures.len())
            .saturating_add(self.upload_failures.len());
    }
}

impl From<&Status> for Attention {
    fn from(status: &Status) -> Self {
        return Self {
            conflicts: status.conflicts.clone(),
            deletions_paused: status.deletions_paused,
            deletions_paused_list: status.deletions_paused_list.clone(),
            pin_failures: status.pin_failures.clone(),
            upload_failures: status.upload_failures.clone(),
        };
    }
}

#[derive(Clone)]
pub(crate) struct Daemon {
    bus: gio::DBusConnection,
}

impl Daemon {
    /// Sends the deletions held back by the safety limit to the Drive trash: those of `list`, the
    /// one shown. It fails when another deletion came since.
    pub(crate) async fn confirm_deletions(
        &self,
        list: &DeletionList,
    ) -> Result<(), CallError> {
        return self
            .call(
                "ConfirmDeletions",
                Some(&(list.as_str(),).to_variant()),
                None,
                10_000,
            )
            .await
            .map(drop);
    }

    pub(crate) async fn connect() -> Result<Self, glib::Error> {
        return gio::bus_get_future(gio::BusType::Session)
            .await
            .map(|bus| return Self { bus });
    }

    /// Irreversible: confirmed by the user first. Only these items go.
    pub(crate) async fn delete_forever(
        &self,
        ids: &[TrashId],
    ) -> Result<(), CallError> {
        return in_parts(ids, async |part| {
            return self
                .call(
                    "DeleteForever",
                    Some(&ids_variant(part)),
                    None,
                    60_000,
                )
                .await
                .map(drop);
        })
        .await;
    }

    /// Follows the daemon from now on. Subscribe first, then read the state: no change is lost.
    #[must_use = "the changes come only through this value"]
    pub(crate) fn events(&self) -> Events {
        let (sender, receiver) = mpsc::unbounded();
        let subscriptions = SIGNALS
            .iter()
            .map(|signal| {
                let sender = sender.clone();
                let read = signal.read;
                return self.bus.subscribe_to_signal(
                    Some(signal.sender),
                    Some(signal.interface),
                    Some(signal.member),
                    Some(signal.path),
                    signal.arg0,
                    gio::DBusSignalFlags::NONE,
                    move |emitted| {
                        match read(emitted.parameters) {
                            None => {}
                            Some(event) => {
                                // A closed receiver also drops this subscription.
                                sender.unbounded_send(event).unwrap_or_default();
                            }
                        }
                    },
                );
            })
            .collect();
        return Events {
            _subscriptions: subscriptions,
            receiver,
        };
    }

    /// Asks systemd to send (`true`) or to stop the changes of its units. It sends them only to
    /// subscribers.
    pub(crate) async fn follow_service(
        &self,
        follow: bool,
    ) {
        let method = subscription_method(follow);
        let answer = self
            .bus
            .call_future(
                Some(SYSTEMD),
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                method,
                None,
                None,
                gio::DBusCallFlags::NONE,
                10_000,
            )
            .await;
        // Without systemd, nothing tells the failures of a start.
        match answer {
            Err(error) => {
                log(&format!(
                    "systemd {method}: {}",
                    readable(error.message())
                ));
            }
            Ok(_) => {}
        }
    }

    pub(crate) async fn restore(
        &self,
        ids: &[TrashId],
    ) -> Result<(), CallError> {
        return self
            .call(
                "Restore",
                Some(&ids_variant(ids)),
                None,
                60_000,
            )
            .await
            .map(drop);
    }

    /// Checks or unchecks "Always keep on this device".
    pub(crate) async fn set_kept(
        &self,
        kept: bool,
        paths: &[SyncedPath],
    ) -> Result<(), CallError> {
        let paths: Vec<String> = paths.iter().map(ToString::to_string).collect();
        let parameters = (paths, kept).to_variant();
        return self
            .call(
                "SetKept",
                Some(&parameters),
                None,
                60_000,
            )
            .await
            .map(drop);
    }

    /// Saves and applies `prefs`; tells whether a restart is needed for the rest.
    pub(crate) async fn set_settings(
        &self,
        prefs: &Prefs,
    ) -> Result<bool, CallError> {
        let json = serde_json::to_string(prefs).map_err(CallError::Encode).or_error()?;
        let reply = self
            .call(
                "SetSettings",
                Some(&(json,).to_variant()),
                Some(&SavedReply::static_variant_type()),
                60_000,
            )
            .await
            .or_error()?;
        return reply
            .get::<SavedReply>()
            .map(|saved| return saved.restart_needed)
            .ok_or(CallError::ReplyType);
    }

    pub(crate) async fn settings(&self) -> Result<Prefs, CallError> {
        return self.call_json("Settings", 10_000).await;
    }

    /// Fails when the daemon is not running, or does not answer within 10 s.
    pub(crate) async fn status(&self) -> Result<Status, StatusError> {
        let reply = self
            .call_raw(
                "Status",
                None,
                Some(&JsonReply::static_variant_type()),
                10_000,
            )
            .await
            .map_err(StatusError::from_call)
            .or_error()?;
        return from_json(&reply).map_err(StatusError::Stopped);
    }

    pub(crate) async fn trash(&self) -> Result<Vec<TrashItem>, CallError> {
        return self.call_json("Trash", 60_000).await;
    }

    async fn call(
        &self,
        method: &str,
        parameters: Option<&glib::Variant>,
        reply_type: Option<&glib::VariantTy>,
        timeout_ms: i32,
    ) -> Result<glib::Variant, CallError> {
        return self
            .call_raw(
                method,
                parameters,
                reply_type,
                timeout_ms,
            )
            .await
            .map_err(CallError::Refused);
    }

    /// Calls `method`, whose reply is one JSON string.
    async fn call_json<T>(
        &self,
        method: &str,
        timeout_ms: i32,
    ) -> Result<T, CallError>
    where
        T: DeserializeOwned,
    {
        let reply = self
            .call(
                method,
                None,
                Some(&JsonReply::static_variant_type()),
                timeout_ms,
            )
            .await
            .or_error()?;
        return from_json(&reply);
    }

    async fn call_raw(
        &self,
        method: &str,
        parameters: Option<&glib::Variant>,
        reply_type: Option<&glib::VariantTy>,
        timeout_ms: i32,
    ) -> Result<glib::Variant, glib::Error> {
        return self
            .bus
            .call_future(
                Some(BUS_NAME),
                OBJECT_PATH,
                INTERFACE,
                method,
                parameters,
                reply_type,
                gio::DBusCallFlags::NONE,
                timeout_ms,
            )
            .await;
    }
}

/// The changes, in the order of the bus. The subscriptions stop when this is dropped.
pub(crate) struct Events {
    _subscriptions: Vec<gio::SignalSubscription>,
    receiver: mpsc::UnboundedReceiver<Event>,
}

impl Events {
    /// Forgets the changes received so far.
    pub(crate) fn clear(&mut self) {
        while self.receiver.try_recv().is_ok() {}
    }

    /// The next change. `None` if the connection to the bus closed.
    pub(crate) async fn next(&mut self) -> Option<Event> {
        return self.receiver.next().await;
    }
}

/// The reply of a method, or the content of a signal, that is one JSON string.
#[derive(glib::Variant)]
struct JsonReply {
    json: String,
}

/// `NameOwnerChanged`. The order of the fields is the one of D-Bus.
// hardening: keep
#[derive(glib::Variant)]
struct OwnerChange {
    name: String,
    old_owner: String,
    new_owner: String,
}

/// `PropertiesChanged`. The order of the fields is the one of D-Bus.
// hardening: keep
#[derive(glib::Variant)]
struct PropertiesChange {
    interface: String,
    changed: HashMap<String, glib::Variant>,
    invalidated: Vec<String>,
}

/// The reply of `SetSettings`.
#[derive(glib::Variant)]
struct SavedReply {
    restart_needed: bool,
}

/// A signal on the bus, and how to read it.
struct Signal {
    arg0: Option<&'static str>,
    interface: &'static str,
    member: &'static str,
    path: &'static str,
    read: fn(&glib::Variant) -> Option<Event>,
    sender: &'static str,
}

/// `StatesChanged`.
#[derive(glib::Variant)]
struct StatesChange {
    paths: Vec<String>,
}

fn from_json<T>(parameters: &glib::Variant) -> Result<T, CallError>
where
    T: DeserializeOwned,
{
    let reply = match parameters.get::<JsonReply>() {
        None => return Err(CallError::ReplyType),
        Some(reply) => reply,
    };
    return serde_json::from_str(&reply.json).map_err(CallError::Decode);
}

/// The IDs as the only parameter of a method.
fn ids_variant(ids: &[TrashId]) -> glib::Variant {
    let texts: Vec<&str> = ids.iter().map(|id| return id.as_str()).collect();
    return (texts,).to_variant();
}

/// Calls `send` with each part of `ids`: a call has a time limit. A refused part does not stop the
/// others, and the first error is given. Without an answer in time, the others would wait too.
async fn in_parts<F>(
    ids: &[TrashId],
    send: F,
) -> Result<(), CallError>
where
    F: AsyncFn(&[TrashId]) -> Result<(), CallError>,
{
    let mut done = Ok(());
    for part in ids.chunks(DELETED_PER_CALL) {
        let answer = send(part).await;
        let silent = answer.as_ref().is_err_and(CallError::is_timeout);
        done = done.and(answer);
        if silent {
            break;
        }
    }
    return done;
}

/// `NameOwnerChanged`: an empty owner means that the daemon left.
fn owner_changed(parameters: &glib::Variant) -> Option<Event> {
    let change = parameters.get::<OwnerChange>().or_none()?;
    return Some(Event::Running(
        !change.new_owner.is_empty(),
    ));
}

/// Drops the `GDBus.Error:org.freedesktop.DBus.Error.Failed: ` prefix of remote errors.
fn readable(message: &str) -> &str {
    return message
        .strip_prefix("GDBus.Error:")
        .and_then(|rest| return rest.split_once(": "))
        .map_or(message, |(_, text)| return text);
}

/// `StatesChanged`.
fn states_changed(parameters: &glib::Variant) -> Option<Event> {
    let change = parameters.get::<StatesChange>().or_none()?;
    return Some(Event::States(
        change.paths.into_iter().map(SyncedPath::new).collect(),
    ));
}

/// `StatusChanged`.
fn status_changed(parameters: &glib::Variant) -> Option<Event> {
    return from_json(parameters)
        .ok()
        .map(|status| return Event::Status(Box::new(status)));
}

/// The method of systemd that starts or stops the changes of its units.
const fn subscription_method(follow: bool) -> &'static str {
    if follow {
        return "Subscribe";
    }
    return "Unsubscribe";
}

/// `PropertiesChanged` of the unit: only a failure is an event.
fn unit_changed(parameters: &glib::Variant) -> Option<Event> {
    let change = parameters.get::<PropertiesChange>().or_none()?;
    let text = |name: &str| {
        return change.changed.get(name).and_then(glib::Variant::get::<String>);
    };
    return unit_failed(
        text("ActiveState").as_deref(),
        text("SubState").as_deref(),
    )
    .then_some(Event::Failed);
}

/// Whether systemd gave up on the service, or waits to restart it after a failure.
fn unit_failed(
    active: Option<&str>,
    sub: Option<&str>,
) -> bool {
    return active == Some("failed") || sub == Some("auto-restart");
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// Sends 120 IDs, and the first part fails: the size of each part sent, and the error.
    fn send_parts(failure: fn() -> glib::Error) -> (Vec<usize>, CallError) {
        let ids: Vec<TrashId> = (0_u8..120).map(|id| return TrashId::new(format!("id{id}"))).collect();
        let sent = RefCell::new(Vec::new());
        let done = glib::MainContext::new().block_on(in_parts(&ids, async |part| {
            sent.borrow_mut().push(part.len());
            if sent.borrow().len() == 1 {
                return Err(CallError::Refused(failure()));
            }
            return Ok(());
        }));
        return (sent.into_inner(), done.unwrap_err());
    }

    #[test]
    fn a_crashing_or_given_up_service_is_a_failure() {
        let unit = |active: &str, sub: &str| {
            let changed = HashMap::from([
                (
                    "ActiveState".to_owned(),
                    active.to_variant(),
                ),
                ("SubState".to_owned(), sub.to_variant()),
            ]);
            return unit_changed(
                &(
                    "org.freedesktop.systemd1.Unit",
                    changed,
                    Vec::<String>::new(),
                )
                    .to_variant(),
            );
        };
        assert_eq!(
            unit("failed", "failed"),
            Some(Event::Failed)
        );
        assert_eq!(
            unit("activating", "auto-restart"),
            Some(Event::Failed)
        );
        assert_eq!(unit("activating", "start"), None);
        assert_eq!(unit("active", "running"), None);
    }

    #[test]
    fn a_refused_part_does_not_stop_the_others() {
        let refused = || return glib::Error::new(gio::DBusError::Failed, "refused");
        let (sent, error) = send_parts(refused);
        assert_eq!(sent, [50, 50, 20]);
        assert_eq!(error.to_string(), "refused");
    }

    #[test]
    fn a_silent_daemon_stops_the_parts() {
        let silent = || return glib::Error::new(gio::IOErrorEnum::TimedOut, "no answer");
        let (sent, error) = send_parts(silent);
        assert_eq!(sent, [50]);
        assert_eq!(error.to_string(), "no answer");
    }

    #[test]
    fn a_timeout_means_not_responding_anything_else_stopped() {
        let timeout = glib::Error::new(
            gio::IOErrorEnum::TimedOut,
            "Timeout was reached",
        );
        let silent = StatusError::from_call(timeout);
        assert!(
            matches!(silent, StatusError::NotResponding),
            "{silent}"
        );
        let gone = glib::Error::new(
            gio::DBusError::ServiceUnknown,
            "GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown: The name is not activatable",
        );
        let stopped = StatusError::from_call(gone);
        assert!(
            matches!(stopped, StatusError::Stopped(_)),
            "{stopped}"
        );
        assert_eq!(
            stopped.to_string(),
            "The name is not activatable"
        );
    }

    #[test]
    fn ids_go_to_the_daemon_as_one_list_of_texts() {
        let sent = ids_variant(&[TrashId::new("a"), TrashId::new("b")]);
        assert_eq!(sent, (vec!["a", "b"],).to_variant());
        assert_eq!(sent.type_().as_str(), "(as)");
    }

    #[test]
    fn json_replies_are_read_or_refused() {
        let prefs: Prefs = from_json(
            &(
                r#"{"cache_max_bytes": 5, "max_delete": 1,
            "mount_point": "/d", "poll_interval_secs": 60, "read_only": false,
            "thumbnail_max_bytes": 0}"#,
            )
                .to_variant(),
        )
        .unwrap();
        assert_eq!(prefs.cache_max_bytes, 5);
        let wrong_type = from_json::<Prefs>(&(true,).to_variant()).unwrap_err();
        assert!(
            matches!(wrong_type, CallError::ReplyType),
            "{wrong_type}"
        );
        assert_eq!(
            wrong_type.to_string(),
            "unexpected reply from the daemon"
        );
        let not_json = from_json::<Prefs>(&("not json",).to_variant()).unwrap_err();
        assert!(
            matches!(not_json, CallError::Decode(_)),
            "{not_json}"
        );
    }

    #[test]
    fn remote_errors_lose_their_d_bus_prefix() {
        assert_eq!(
            readable("GDBus.Error:org.freedesktop.DBus.Error.InvalidArgs: /x: no such item"),
            "/x: no such item"
        );
        assert_eq!(
            readable("Timeout was reached"),
            "Timeout was reached"
        );
    }

    #[test]
    fn signals_of_the_daemon_and_of_the_bus_become_events() {
        let owner = |new: &str| return owner_changed(&(BUS_NAME, ":1.1", new).to_variant());
        assert_eq!(
            owner(":1.2"),
            Some(Event::Running(true))
        );
        assert_eq!(owner(""), Some(Event::Running(false)));
        let paths = vec!["/home/u/Drive/a.txt".to_owned()];
        assert_eq!(
            states_changed(&(paths,).to_variant()),
            Some(Event::States(vec![SyncedPath::new(
                "/home/u/Drive/a.txt"
            )]))
        );
        let json = r#"{"mount_point": "/home/u/Drive", "online": true}"#;
        let status = match status_changed(&(json,).to_variant()) {
            Some(Event::Status(status)) => status,
            other => panic!("{other:?}"),
        };
        assert!(status.online);
        assert_eq!(
            status_changed(&("not json",).to_variant()),
            None
        );
    }
}
