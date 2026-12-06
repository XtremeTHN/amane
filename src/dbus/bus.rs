use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, Once};
use std::thread;

use zbus::blocking::Connection;
use zbus::blocking::fdo::DBusProxy;
use zbus::fdo::{RequestNameFlags, RequestNameReply};

use super::{Argument, Value, convert};

/*
 * one connection per bus for the whole program, every service thread shares
 * it; none when the bus could not be reached, and then every call answers
 * with nothing. it is tried once, so a bus that starts later needs a restart
 */
static SESSION: LazyLock<Option<Connection>> = LazyLock::new(|| Connection::session().ok());

static SYSTEM: LazyLock<Option<Connection>> = LazyLock::new(|| Connection::system().ok());

type WatcherCallback = Box<dyn FnOnce() + Send>;
static WATCHER_NAMES: LazyLock<Mutex<HashMap<String, Vec<WatcherCallback>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Copy)]
pub struct Bus {
    pub(crate) connection: Option<&'static Connection>,
}

impl Bus {
    // the user's own programs: media players, notifications, the tray
    pub fn session() -> Self {
        Self {
            connection: SESSION.as_ref(),
        }
    }

    // programs shared by every user: NetworkManager, UPower, logind
    pub fn system() -> Self {
        Self {
            connection: SYSTEM.as_ref(),
        }
    }

    /*
     * a failed call gives Value::Nothing instead of panicking,
     * because a player or network service that is not running is normal
     */
    pub fn call(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        method: &str,
        arguments: &[Argument],
    ) -> Value {
        let Some(connection) = self.connection else {
            return Value::Nothing;
        };

        let reply = if arguments.is_empty() {
            connection.call_method(Some(destination), path, Some(interface), method, &())
        } else {
            let body = convert::body(arguments);

            connection.call_method(Some(destination), path, Some(interface), method, &body)
        };

        let Ok(reply) = reply else {
            return Value::Nothing;
        };

        let mut values = convert::arguments(&reply);

        // most methods answer with one value, so it comes back on its own
        match values.len() {
            0 => Value::Nothing,
            1 => values.remove(0),
            _ => Value::List(values),
        }
    }

    pub fn property(&self, destination: &str, path: &str, interface: &str, name: &str) -> Value {
        let arguments = [Argument::from(interface), Argument::from(name)];

        self.call(
            destination,
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            &arguments,
        )
    }

    pub fn set_property(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        name: &str,
        value: Argument,
    ) {
        // a property can be of any kind, so the new value travels as a variant
        let arguments = [
            Argument::from(interface),
            Argument::from(name),
            Argument::Variant(Box::new(value)),
        ];

        self.call(
            destination,
            path,
            "org.freedesktop.DBus.Properties",
            "Set",
            &arguments,
        );
    }

    // sent to everyone watching, and a failed send only means nobody hears it
    pub fn emit(&self, path: &str, interface: &str, name: &str, arguments: &[Argument]) {
        let Some(connection) = self.connection else {
            return;
        };

        if arguments.is_empty() {
            let _ = connection.emit_signal(None::<&str>, path, interface, name, &());

            return;
        }

        let body = convert::body(arguments);

        let _ = connection.emit_signal(None::<&str>, path, interface, name, &body);
    }

    // false when another program already owns the name, amane never takes it from them
    pub fn own(&self, name: &str) -> bool {
        let Some(connection) = self.connection else {
            return false;
        };

        let flags = RequestNameFlags::DoNotQueue.into();

        let reply = connection.request_name_with_flags(name, flags);

        matches!(
            reply,
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner)
        )
    }

    pub fn watch(&self) {
        static STARTED: Once = Once::new();

        STARTED.call_once(|| {
            thread::spawn(|| {
                let Some(connection) = Bus::session().connection else {
                    return;
                };

                let signals = match DBusProxy::new(connection)
                    .and_then(|proxy| proxy.receive_name_owner_changed())
                {
                    Ok(signals) => signals,
                    Err(error) => {
                        return;
                    }
                };

                for signal in signals {
                    let Ok(args) = signal.args() else {
                        continue;
                    };

                    // a name that gained an owner has not vanished
                    if args.new_owner().is_some() {
                        continue;
                    }

                    let callbacks = WATCHER_NAMES
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(args.name().as_str());

                    // the lock is released first: a callback may watch another name
                    for callback in callbacks.into_iter().flatten() {
                        callback();
                    }
                }
            });
        });
    }

    pub fn watch_name(&self, name: String, callback: impl FnOnce() + Send + 'static) {
        WATCHER_NAMES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(name)
            .or_default()
            .push(Box::new(callback));
    }

    pub fn name_owner(&self, name: &str) -> Option<String> {
        let reply = self
            .connection?
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetNameOwner",
                &(name,),
            )
            .ok()?;

        reply.body().deserialize::<String>().ok()
    }
}
