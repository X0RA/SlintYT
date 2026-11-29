//! Linux D-Bus sleep and idle inhibition.
//!
//! Keeps display inhibition (session bus) and system idle inhibition
//! (`systemd-logind` on the system bus) independent so either can succeed when
//! the other service is absent. All `Drop` cleanup is fallible and never panics.

use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result, bail};
use zbus::{
    blocking::{Connection, connection::Builder, fdo::DBusProxy},
    names::BusName,
    zvariant::{OwnedFd, OwnedObjectPath, Value},
};

const CALL_TIMEOUT: Duration = Duration::from_secs(2);
const APP_ID: &str = "slintyt";
const APP_NAME: &str = "SlintYT";
const REASON: &str = "Video playback";

// org.gnome.SessionManager / org.freedesktop.portal.Inhibit idle flag.
const INHIBIT_IDLE: u32 = 8;

const SCREENSAVER_SERVICE: &str = "org.freedesktop.ScreenSaver";
const SCREENSAVER_PATH: &str = "/org/freedesktop/ScreenSaver";
const SCREENSAVER_IFACE: &str = "org.freedesktop.ScreenSaver";

const GNOME_SERVICE: &str = "org.gnome.SessionManager";
const GNOME_PATH: &str = "/org/gnome/SessionManager";
const GNOME_IFACE: &str = "org.gnome.SessionManager";

const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_INHIBIT_IFACE: &str = "org.freedesktop.portal.Inhibit";
const PORTAL_REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

const LOGIN1_SERVICE: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_IFACE: &str = "org.freedesktop.login1.Manager";

enum DisplayBackend {
    ScreenSaver(u32),
    GnomeSession(u32),
    Portal(OwnedObjectPath),
}

/// Holds a session D-Bus display/screensaver inhibition until dropped.
pub(super) struct DisplayInhibitor {
    conn: Connection,
    backend: DisplayBackend,
}

impl DisplayInhibitor {
    pub(super) fn acquire() -> Result<Self> {
        let conn = Builder::session()?
            .method_timeout(CALL_TIMEOUT)
            .build()
            .context("Could not connect to the session D-Bus")?;
        let dbus = DBusProxy::new(&conn).context("Could not create session DBusProxy")?;
        let mut last_error: Option<anyhow::Error> = None;

        if has_owner(&dbus, SCREENSAVER_SERVICE) {
            match inhibit_screensaver(&conn) {
                Ok(cookie) => {
                    return Ok(Self {
                        conn,
                        backend: DisplayBackend::ScreenSaver(cookie),
                    });
                }
                Err(error) => last_error = Some(error),
            }
        }

        if has_owner(&dbus, GNOME_SERVICE) {
            match inhibit_gnome(&conn) {
                Ok(cookie) => {
                    return Ok(Self {
                        conn,
                        backend: DisplayBackend::GnomeSession(cookie),
                    });
                }
                Err(error) => last_error = Some(error),
            }
        }

        // The desktop portal can be D-Bus activated on its first request.
        let path = inhibit_portal(&conn).with_context(|| match last_error {
            Some(error) => {
                format!("Session display inhibitor failed ({error:#}), then portal fallback failed")
            }
            None => "No session display inhibitor available, portal fallback failed".into(),
        })?;
        Ok(Self {
            conn,
            backend: DisplayBackend::Portal(path),
        })
    }
}

impl Drop for DisplayInhibitor {
    fn drop(&mut self) {
        let result = match &self.backend {
            DisplayBackend::ScreenSaver(cookie) => self.conn.call_method(
                Some(SCREENSAVER_SERVICE),
                SCREENSAVER_PATH,
                Some(SCREENSAVER_IFACE),
                "UnInhibit",
                &(*cookie,),
            ),
            DisplayBackend::GnomeSession(cookie) => self.conn.call_method(
                Some(GNOME_SERVICE),
                GNOME_PATH,
                Some(GNOME_IFACE),
                "Uninhibit",
                &(*cookie,),
            ),
            DisplayBackend::Portal(request_path) => self.conn.call_method(
                Some(PORTAL_SERVICE),
                request_path.as_str(),
                Some(PORTAL_REQUEST_IFACE),
                "Close",
                &(),
            ),
        };
        if let Err(error) = result {
            eprintln!("Could not release D-Bus display inhibitor: {error}");
        }
    }
}

/// Holds a `systemd-logind` `"idle"` inhibitor lock until dropped.
///
/// Intentionally inhibits `"idle"` rather than `"sleep"` so idle timeouts are
/// blocked without preventing explicit manual or lid-close suspend.
pub(super) struct IdleInhibitor {
    _fd: OwnedFd,
}

impl IdleInhibitor {
    pub(super) fn acquire() -> Result<Self> {
        let conn = Builder::system()?
            .method_timeout(CALL_TIMEOUT)
            .build()
            .context("Could not connect to the system D-Bus")?;
        let dbus = DBusProxy::new(&conn).context("Could not create system DBusProxy")?;
        if !has_owner(&dbus, LOGIN1_SERVICE) {
            bail!("org.freedesktop.login1 is not running");
        }
        let reply = conn
            .call_method(
                Some(LOGIN1_SERVICE),
                LOGIN1_PATH,
                Some(LOGIN1_IFACE),
                "Inhibit",
                &("idle", APP_NAME, REASON, "block"),
            )
            .context("org.freedesktop.login1.Manager.Inhibit failed")?;
        let fd: OwnedFd = reply
            .body()
            .deserialize()
            .context("Invalid file descriptor from systemd-logind")?;
        Ok(Self { _fd: fd })
    }
}

fn has_owner(dbus: &DBusProxy<'_>, service: &str) -> bool {
    BusName::try_from(service)
        .ok()
        .and_then(|name| dbus.name_has_owner(name).ok())
        .unwrap_or(false)
}

fn inhibit_screensaver(conn: &Connection) -> Result<u32> {
    let reply = conn
        .call_method(
            Some(SCREENSAVER_SERVICE),
            SCREENSAVER_PATH,
            Some(SCREENSAVER_IFACE),
            "Inhibit",
            &(APP_ID, REASON),
        )
        .context("org.freedesktop.ScreenSaver.Inhibit failed")?;
    reply
        .body()
        .deserialize()
        .context("Invalid cookie from org.freedesktop.ScreenSaver")
}

fn inhibit_gnome(conn: &Connection) -> Result<u32> {
    let reply = conn
        .call_method(
            Some(GNOME_SERVICE),
            GNOME_PATH,
            Some(GNOME_IFACE),
            "Inhibit",
            &(APP_ID, 0u32, REASON, INHIBIT_IDLE),
        )
        .context("org.gnome.SessionManager.Inhibit failed")?;
    reply
        .body()
        .deserialize()
        .context("Invalid cookie from org.gnome.SessionManager")
}

fn inhibit_portal(conn: &Connection) -> Result<OwnedObjectPath> {
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("reason", Value::from(REASON));
    let reply = conn
        .call_method(
            Some(PORTAL_SERVICE),
            PORTAL_PATH,
            Some(PORTAL_INHIBIT_IFACE),
            "Inhibit",
            &("", INHIBIT_IDLE, options),
        )
        .context("org.freedesktop.portal.Inhibit.Inhibit failed")?;
    reply
        .body()
        .deserialize()
        .context("Invalid request path from org.freedesktop.portal.Inhibit")
}
