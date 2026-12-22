use glib::prelude::*;
use glib::variant::ObjectPath;
use gtk4::{gio, glib};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const DESKTOP: &str = "/org/freedesktop/portal/desktop";
const LOCATION: &str = "org.freedesktop.portal.Location";
type Signals = Rc<RefCell<Vec<(String, glib::Variant)>>>;

async fn call(
    connection: &gio::DBusConnection,
    path: &str,
    interface: &str,
    method: &str,
    parameters: Option<&glib::Variant>,
) -> Result<glib::Variant, String> {
    connection
        .call_future(
            Some(PORTAL),
            path,
            interface,
            method,
            parameters,
            None,
            gio::DBusCallFlags::NONE,
            5000,
        )
        .await
        .map_err(|error| error.to_string())
}

async fn wait_signal(
    signals: &Signals,
    path: &str,
    timeout: Duration,
) -> Result<glib::Variant, String> {
    let start = Instant::now();
    loop {
        let found = {
            let mut signals = signals.borrow_mut();
            signals
                .iter()
                .position(|(signal_path, _)| signal_path == path)
                .map(|index| signals.remove(index).1)
        };
        if let Some(value) = found {
            return Ok(value);
        }
        if start.elapsed() >= timeout {
            return Err("Location request timed out".into());
        }
        glib::timeout_future(Duration::from_millis(100)).await;
    }
}

async fn request(
    connection: &gio::DBusConnection,
    signals: &Signals,
    method: &str,
    parameters: &glib::Variant,
) -> Result<HashMap<String, glib::Variant>, String> {
    let reply = call(connection, DESKTOP, LOCATION, method, Some(parameters)).await?;
    let (path,) = reply
        .get::<(ObjectPath,)>()
        .ok_or("Invalid location portal response")?;
    let response = wait_signal(signals, &path, Duration::from_secs(15)).await;
    if response.is_err() {
        if let Err(error) = call(
            connection,
            &path,
            "org.freedesktop.portal.Request",
            "Close",
            None,
        )
        .await
        {
            eprintln!("Could not close location request: {error}");
        }
    }
    let (code, results) = response?
        .get::<(u32, HashMap<String, glib::Variant>)>()
        .ok_or("Invalid location portal response")?;
    if code != 0 {
        return Err("Location access was not granted".into());
    }
    Ok(results)
}

pub async fn current_position() -> Result<(f64, f64), String> {
    let connection = gio::bus_get_future(gio::BusType::Session)
        .await
        .map_err(|error| error.to_string())?;
    position_on_connection(&connection).await
}

async fn position_on_connection(connection: &gio::DBusConnection) -> Result<(f64, f64), String> {
    let responses: Signals = Rc::default();
    let updates: Signals = Rc::default();
    let response_queue = responses.clone();
    let _responses = connection.subscribe_to_signal(
        Some(PORTAL),
        Some("org.freedesktop.portal.Request"),
        Some("Response"),
        None,
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            response_queue
                .borrow_mut()
                .push((signal.object_path.to_owned(), signal.parameters.clone()))
        },
    );
    let update_queue = updates.clone();
    let _updates = connection.subscribe_to_signal(
        Some(PORTAL),
        Some(LOCATION),
        Some("LocationUpdated"),
        Some(DESKTOP),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if let Some((session, location)) = signal
                .parameters
                .get::<(ObjectPath, HashMap<String, glib::Variant>)>()
            {
                update_queue
                    .borrow_mut()
                    .push((session.to_string(), location.to_variant()));
            }
        },
    );
    let token = glib::uuid_string_random().replace('-', "_");
    let options = HashMap::from([
        (
            "session_handle_token",
            format!("oldbill_session_{token}").to_variant(),
        ),
        ("accuracy", 4u32.to_variant()),
    ]);
    let (session,) = call(
        connection,
        DESKTOP,
        LOCATION,
        "CreateSession",
        Some(&(options,).to_variant()),
    )
    .await?
    .get::<(ObjectPath,)>()
    .ok_or("Location portal did not return a session")?;

    let result = async {
        let options = HashMap::from([(
            "handle_token",
            format!("oldbill_start_{token}").to_variant(),
        )]);
        request(
            connection,
            &responses,
            "Start",
            &(session.clone(), "", options).to_variant(),
        )
        .await?;
        let location = wait_signal(&updates, &session, Duration::from_secs(10)).await?;
        let values = location
            .get::<HashMap<String, glib::Variant>>()
            .ok_or("Invalid location data")?;
        let lat = values
            .get("Latitude")
            .and_then(|value| value.get::<f64>())
            .ok_or("Location has no latitude")?;
        let lng = values
            .get("Longitude")
            .and_then(|value| value.get::<f64>())
            .ok_or("Location has no longitude")?;
        Ok((lat, lng))
    }
    .await;
    if let Err(error) = call(
        connection,
        &session,
        "org.freedesktop.portal.Session",
        "Close",
        None,
    )
    .await
    {
        eprintln!("Could not close location session: {error}");
    }
    result
}

pub fn in_uk(lat: f64, lng: f64) -> bool {
    if !lat.is_finite() || !lng.is_finite() {
        return false;
    }
    let polygons: Vec<Vec<Vec<[f64; 2]>>> = serde_json::from_str(include_str!("uk-boundary.json"))
        .expect("bundled UK boundary is valid");
    polygons.iter().any(|polygon| {
        let in_ring = |ring: &Vec<[f64; 2]>| {
            let mut inside = false;
            for (a, b) in ring
                .iter()
                .zip(ring.iter().cycle().skip(1))
                .take(ring.len())
            {
                if (a[1] > lat) != (b[1] > lat)
                    && lng < (b[0] - a[0]) * (lat - a[1]) / (b[1] - a[1]) + a[0]
                {
                    inside = !inside;
                }
            }
            inside
        };
        polygon.first().is_some_and(in_ring) && !polygon.iter().skip(1).any(in_ring)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn recognises_uk_land_not_nearby_countries_or_sea() {
        for (lat, lng) in [
            (51.5072, -0.1276),
            (55.9533, -3.1883),
            (51.4816, -3.1791),
            (54.5973, -5.9301),
            (60.155, -1.145),
        ] {
            assert!(in_uk(lat, lng), "{lat}, {lng}");
        }
        for (lat, lng) in [
            (53.3498, -6.2603),
            (48.8566, 2.3522),
            (54.0, -4.5),
            (f64::NAN, 0.0),
        ] {
            assert!(!in_uk(lat, lng), "{lat}, {lng}");
        }
    }

    #[test]
    fn location_portal_handles_early_updates_and_denial() {
        let bus = gio::TestDBus::new(gio::TestDBusFlags::NONE);
        bus.up();
        let address = bus.bus_address().unwrap();
        let connect = || {
            gio::DBusConnection::for_address_sync(
                &address,
                gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                    | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                None,
                None::<&gio::Cancellable>,
            )
            .unwrap()
        };
        let service = connect();
        let client = connect();
        service
            .call_sync(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                Some(&(PORTAL, 0u32).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                5000,
                None::<&gio::Cancellable>,
            )
            .unwrap();
        let node = gio::DBusNodeInfo::for_xml(r#"<node>
              <interface name="org.freedesktop.portal.Location">
                <method name="CreateSession"><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
                <method name="Start"><arg type="o" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
                <signal name="LocationUpdated"><arg type="o"/><arg type="a{sv}"/></signal>
              </interface>
              <interface name="org.freedesktop.portal.Session"><method name="Close"/></interface>
            </node>"#).unwrap();
        let session = ObjectPath::try_from("/org/freedesktop/portal/desktop/session/test").unwrap();
        let request = ObjectPath::try_from("/org/freedesktop/portal/desktop/request/test").unwrap();
        let denied = Rc::new(Cell::new(false));
        let denied_for_service = denied.clone();
        let session_for_service = session.clone();
        let _location_registration = service
            .register_object(DESKTOP, &node.lookup_interface(LOCATION).unwrap())
            .method_call(move |connection, _, _, _, method, _, invocation| {
                if method == "CreateSession" {
                    invocation.return_value(Some(&(session_for_service.clone(),).to_variant()));
                } else {
                    let values = HashMap::from([
                        ("Latitude", 51.5072f64.to_variant()),
                        ("Longitude", (-0.1276f64).to_variant()),
                    ]);
                    connection
                        .emit_signal(
                            None,
                            DESKTOP,
                            LOCATION,
                            "LocationUpdated",
                            Some(&(session_for_service.clone(), values).to_variant()),
                        )
                        .unwrap();
                    let results: HashMap<String, glib::Variant> = HashMap::new();
                    connection
                        .emit_signal(
                            None,
                            &request,
                            "org.freedesktop.portal.Request",
                            "Response",
                            Some(&(u32::from(denied_for_service.get()), results).to_variant()),
                        )
                        .unwrap();
                    invocation.return_value(Some(&(request.clone(),).to_variant()));
                }
            })
            .build()
            .unwrap();
        let closed = Rc::new(Cell::new(0));
        let closed_for_service = closed.clone();
        let _session_registration = service
            .register_object(
                &session,
                &node
                    .lookup_interface("org.freedesktop.portal.Session")
                    .unwrap(),
            )
            .method_call(move |_, _, _, _, _, _, invocation| {
                closed_for_service.set(closed_for_service.get() + 1);
                invocation.return_value(None);
            })
            .build()
            .unwrap();
        let context = glib::MainContext::default();
        assert_eq!(
            context.block_on(position_on_connection(&client)).unwrap(),
            (51.5072, -0.1276)
        );
        denied.set(true);
        assert!(
            context
                .block_on(position_on_connection(&client))
                .unwrap_err()
                .contains("not granted")
        );
        assert_eq!(closed.get(), 2);
        client.close_sync(None::<&gio::Cancellable>).unwrap();
        service.close_sync(None::<&gio::Cancellable>).unwrap();
        bus.down();
    }
}
