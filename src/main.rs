use gtk4::Label;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::Duration;
use uk_police_api::{Client, Crime, LatLng};
use webkit6::WebView;
use webkit6::prelude::*;

mod cache;
mod location;
mod search;
mod ui;

const APP_ID: &str = "io.github.mikaeldui.TheOldBill";

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(ui::build_ui);
    app.run()
}

fn parse_query(
    lat: &str,
    lng: &str,
    date: &str,
) -> Result<(f64, f64, Option<String>), &'static str> {
    let lat: f64 = lat.trim().parse().map_err(|_| "Enter a valid latitude.")?;
    let lng: f64 = lng.trim().parse().map_err(|_| "Enter a valid longitude.")?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lng) {
        return Err("Latitude must be between -90 and 90 and longitude between -180 and 180.");
    }

    let date = date.trim();
    if date.is_empty() {
        return Ok((lat, lng, None));
    }
    let bytes = date.as_bytes();
    if bytes.len() != 7
        || bytes[4] != b'-'
        || !bytes[..4].iter().chain(&bytes[5..]).all(u8::is_ascii_digit)
        || &bytes[5..] < b"01".as_slice()
        || &bytes[5..] > b"12".as_slice()
        || &bytes[..4] == b"0000"
    {
        return Err("Enter a month in YYYY-MM format, or leave it blank for the latest.");
    }
    Ok((lat, lng, Some(date.to_string())))
}

fn crime_features(crimes: &[Crime]) -> Vec<Value> {
    crimes
        .iter()
        .filter_map(|crime| {
            let location = crime.location.as_ref()?;
            let (lat, lng, _) = parse_query(&location.latitude, &location.longitude, "").ok()?;
            Some(json!({
                "type": "Feature",
                "geometry": {"type": "Point", "coordinates": [lng, lat]},
                "properties": {
                    "description": format!("{} · {} · {}", crime.category.replace('-', " "), crime.month, location.street.name)
                }
            }))
        })
        .collect()
}

#[derive(Default)]
struct MapData {
    lat: f64,
    lng: f64,
    crimes: Vec<Value>,
    outcomes: Vec<Value>,
    stops: Vec<Value>,
    neighbourhoods: Vec<Value>,
}

impl MapData {
    fn as_json(&self) -> Value {
        json!({
            "lat": self.lat, "lng": self.lng,
            "features": self.crimes, "outcomes": self.outcomes, "stops": self.stops,
            "neighbourhoods": self.neighbourhoods
        })
    }
}

fn boundary_feature(name: &str, points: &[LatLng]) -> Result<Value, String> {
    let mut ring = Vec::with_capacity(points.len() + 1);
    for point in points {
        let (lat, lng, _) = parse_query(&point.latitude, &point.longitude, "")
            .map_err(|error| format!("{name}: {error}"))?;
        ring.push(vec![lng, lat]);
    }
    let distinct = ring
        .iter()
        .enumerate()
        .filter(|(index, point)| !ring[..*index].contains(point))
        .take(3)
        .count();
    if distinct < 3 {
        return Err(format!("{name}: boundary has too few points"));
    }
    if ring.first() != ring.last() {
        ring.push(ring[0].clone());
    }
    if ring.len() < 4 {
        return Err(format!("{name}: boundary has too few points"));
    }
    Ok(json!({
        "type": "Feature",
        "geometry": {"type": "Polygon", "coordinates": [ring]},
        "properties": {"name": name}
    }))
}

fn run_map_script(map: &WebView, script: &str, status: &Label) {
    let status = status.clone();
    map.evaluate_javascript(
        script,
        None,
        None,
        None::<&gtk4::gio::Cancellable>,
        move |result| {
            if let Err(error) = result {
                status.set_text(&format!("Could not update the map: {error}"));
            }
        },
    );
}

fn update_map(map: &WebView, data: &MapData, status: &Label) {
    run_map_script(map, &format!("updateCrimeMap({});", data.as_json()), status);
}

fn update_map_data(map: &WebView, data: &MapData, status: &Label) {
    run_map_script(
        map,
        &format!("updateCrimeMap({}, false);", data.as_json()),
        status,
    );
}

enum BoundaryUpdate {
    CacheNotice(String),
    Started {
        force: String,
        total: usize,
    },
    Batch {
        features: Vec<Value>,
        processed: usize,
        failed: usize,
        error: Option<String>,
    },
    RateLimited(u64),
    Failed(String),
    Finished,
}

fn retry_delay(body: &str) -> u64 {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value.get("retry_after").and_then(Value::as_u64))
        .unwrap_or(30)
        .max(1)
}

async fn police_request<T, F, Fut>(
    request: F,
    current: &AtomicU64,
    generation: u64,
    sender: &mpsc::Sender<BoundaryUpdate>,
) -> Result<T, cache::Failure>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, uk_police_api::Error>>,
{
    for attempt in 0..=2 {
        if current.load(Ordering::Relaxed) != generation {
            return Err(cache::Failure::other("Search cancelled."));
        }
        match tokio::time::timeout(Duration::from_secs(15), request()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(uk_police_api::Error::Api { status: 429, body })) if attempt < 2 => {
                let seconds = retry_delay(&body);
                if sender.send(BoundaryUpdate::RateLimited(seconds)).is_err() {
                    return Err(cache::Failure::other("Search cancelled."));
                }
                for _ in 0..seconds {
                    if current.load(Ordering::Relaxed) != generation {
                        return Err(cache::Failure::other("Search cancelled."));
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => return Err(cache::Failure::timeout()),
        }
    }
    unreachable!()
}

async fn cached_police_request<T, F, Fut>(
    key: &str,
    request: F,
    offline: &mut bool,
    current: &AtomicU64,
    generation: u64,
    sender: &mpsc::Sender<BoundaryUpdate>,
) -> Result<T, String>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, uk_police_api::Error>>,
{
    let cache = cache::Cache::new();
    if *offline {
        return cache
            .cached(key)
            .map_err(|error| format!("No usable cached data: {error}"));
    }
    let response = cache
        .fetch(key, police_request(request, current, generation, sender))
        .await
        .map_err(|error| {
            *offline |= error.offline;
            error.message
        })?;
    *offline |= response.offline;
    if current.load(Ordering::Relaxed) != generation {
        return Err("Search cancelled.".into());
    }
    if let Some(note) = response.note {
        let _ = sender.send(BoundaryUpdate::CacheNotice(note));
    }
    Ok(response.data)
}

fn load_neighbourhoods(
    lat: f64,
    lng: f64,
    generation: u64,
    current: Arc<AtomicU64>,
    sender: mpsc::Sender<BoundaryUpdate>,
) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = sender.send(BoundaryUpdate::Failed(error.to_string()));
                return;
            }
        };
        runtime.block_on(async move {
            let client = Client::new();
            let mut offline = false;
            let location = match cached_police_request(
                &format!("locate:{lat}:{lng}"),
                || client.locate_neighbourhood(lat, lng),
                &mut offline,
                &current,
                generation,
                &sender,
            )
            .await
            {
                Ok(location) => location,
                Err(error) => {
                    let _ = sender.send(BoundaryUpdate::Failed(format!(
                        "Could not locate the neighbourhood: {error}"
                    )));
                    return;
                }
            };
            if current.load(Ordering::Relaxed) != generation {
                return;
            }
            let neighbourhoods = match cached_police_request(
                &format!("neighbourhoods:{}", location.force),
                || client.neighbourhoods(&location.force),
                &mut offline,
                &current,
                generation,
                &sender,
            )
            .await
            {
                Ok(neighbourhoods) => neighbourhoods,
                Err(error) => {
                    let _ = sender.send(BoundaryUpdate::Failed(error));
                    return;
                }
            };
            let total = neighbourhoods.len();
            if sender
                .send(BoundaryUpdate::Started {
                    force: location.force.clone(),
                    total,
                })
                .is_err()
            {
                return;
            }
            let mut features = Vec::new();
            let mut failed = 0;
            let mut first_error = None;
            for (index, neighbourhood) in neighbourhoods.iter().enumerate() {
                if current.load(Ordering::Relaxed) != generation {
                    return;
                }
                let result = cached_police_request(
                    &format!("boundary:{}:{}", location.force, neighbourhood.id),
                    || client.neighbourhood_boundary(&location.force, &neighbourhood.id),
                    &mut offline,
                    &current,
                    generation,
                    &sender,
                )
                .await;
                let feature = match result {
                    Ok(points) => boundary_feature(&neighbourhood.name, &points),
                    Err(error) => Err(format!("{}: {error}", neighbourhood.name)),
                };
                match feature {
                    Ok(feature) => features.push(feature),
                    Err(error) => {
                        failed += 1;
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
                let processed = index + 1;
                if (processed % 5 == 0 || processed == total)
                    && sender
                        .send(BoundaryUpdate::Batch {
                            features: std::mem::take(&mut features),
                            processed,
                            failed,
                            error: first_error.clone(),
                        })
                        .is_err()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let _ = sender.send(BoundaryUpdate::Finished);
        });
    });
}

fn start_neighbourhood_load(
    lat: f64,
    lng: f64,
    generation: Arc<AtomicU64>,
    boundary_status: &Label,
    map: &WebView,
    map_data: Rc<RefCell<MapData>>,
    map_ready: Rc<Cell<bool>>,
    map_error_status: &Label,
) {
    let search_generation = generation.fetch_add(1, Ordering::Relaxed) + 1;
    boundary_status.set_text("Loading neighbourhood boundaries…");
    let (sender, receiver) = mpsc::channel();
    load_neighbourhoods(lat, lng, search_generation, generation.clone(), sender);
    let boundary_status = boundary_status.clone();
    let map = map.clone();
    let map_error_status = map_error_status.clone();
    glib::MainContext::default().spawn_local(async move {
        let mut total = 0;
        let mut force = String::new();
        let mut cache_note = String::new();
        loop {
            if generation.load(Ordering::Relaxed) != search_generation {
                break;
            }
            match receiver.try_recv() {
                Ok(BoundaryUpdate::CacheNotice(note)) => {
                    cache_note = format!(" {note}.");
                }
                Ok(BoundaryUpdate::Started { force: name, total: count }) => {
                    force = name;
                    total = count;
                    boundary_status.set_text(&format!("Loading {total} neighbourhoods for {force}…{cache_note}"));
                    if total == 0 {
                        boundary_status.set_text(&format!("No neighbourhoods available for {force}."));
                    }
                }
                Ok(BoundaryUpdate::Batch { features, processed, failed, error }) => {
                    if map_ready.get() && !features.is_empty() {
                        run_map_script(&map, &format!("addNeighbourhoods({});", json!(features)), &map_error_status);
                    }
                    map_data.borrow_mut().neighbourhoods.extend(features);
                    let error_detail = error.map(|message| format!(" First error: {message}")).unwrap_or_default();
                    boundary_status.set_text(&format!("Neighbourhoods for {force}: {processed}/{total} checked, {failed} unavailable.{error_detail}{cache_note}"));
                }
                Ok(BoundaryUpdate::Failed(error)) => {
                    boundary_status.set_text(&format!("Could not load neighbourhoods: {error}"));
                    break;
                }
                Ok(BoundaryUpdate::RateLimited(seconds)) => {
                    boundary_status.set_text(&format!("Police API rate limit reached; retrying in {seconds} seconds…"));
                }
                Ok(BoundaryUpdate::Finished) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    boundary_status.set_text("Neighbourhood loading stopped unexpectedly.");
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => glib::timeout_future(Duration::from_millis(100)).await,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        BoundaryUpdate, boundary_feature, crime_features, parse_query, police_request, retry_delay,
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use uk_police_api::Crime;

    fn crime_with_location(location: serde_json::Value) -> Crime {
        serde_json::from_value(json!({
            "category": "anti-social-behaviour",
            "persistent_id": "",
            "location_subtype": "",
            "id": 1,
            "location": location,
            "context": "",
            "month": "2024-01",
            "location_type": null,
            "outcome_status": null
        }))
        .unwrap()
    }

    #[test]
    fn right_drag_handles_wayland_button_state_and_ends_safely() {
        let script = include_str!("map.html")
            .split_once("<script>\n")
            .unwrap()
            .1
            .split_once("</script>")
            .unwrap()
            .0;
        let context = webkit6::javascriptcore::Context::new();
        let code = format!(
            r#"
            const canvasHandlers = {{}}, windowHandlers = {{}};
            const canvas = {{addEventListener(name, callback) {{ canvasHandlers[name] = callback; }}}};
            const document = {{getElementById() {{ return {{}}; }}}};
            const window = {{addEventListener(name, callback) {{ windowHandlers[name] = callback; }}}};
            const maplibregl = {{Map: class {{
                constructor() {{ this.bearing = 0; this.pitch = 40; }}
                getCanvas() {{ return canvas; }}
                on() {{}}
                stop() {{}}
                getBearing() {{ return this.bearing; }}
                getPitch() {{ return this.pitch; }}
                jumpTo(value) {{ this.bearing = value.bearing; this.pitch = value.pitch; }}
            }}}};
            {script}
            function event(button, buttons, x, y) {{
                return {{button, buttons, clientX: x, clientY: y,
                    preventDefault() {{ this.prevented = true; }},
                    stopPropagation() {{ this.stopped = true; }}}};
            }}
            function check(value, message) {{ if (!value) throw new Error(message); }}
            const left = event(0, 1, 0, 0);
            canvasHandlers.mousedown(left);
            windowHandlers.mousemove(event(0, 1, 50, 30));
            check(!left.stopped && map.getBearing() === 0, 'left drag was intercepted');
            const middle = event(1, 4, 0, 0);
            canvasHandlers.mousedown(middle);
            windowHandlers.mousemove(event(1, 4, 50, 30));
            check(!middle.stopped && map.getBearing() === 0, 'middle drag rotated the map');
            const right = event(2, 2, 10, 20);
            canvasHandlers.mousedown(right);
            check(right.prevented && right.stopped, 'right drag did not start');
            windowHandlers.mousemove(event(1, 4, 60, 50));
            check(map.getBearing() === 40 && map.getPitch() === 25, 'Wayland motion did not rotate and tilt');
            windowHandlers.mousemove(event(0, 0, 70, 50));
            windowHandlers.mousemove(event(1, 4, 80, 50));
            check(map.getBearing() === 40, 'drag continued after button release');
            canvasHandlers.mousedown(event(2, 2, 0, 0));
            windowHandlers.mousemove(event(2, 2, 10, 0));
            windowHandlers.mouseup(event(2, 0, 10, 0));
            windowHandlers.mousemove(event(2, 2, 30, 0));
            check(map.getBearing() === 48, 'drag continued after mouseup');
            canvasHandlers.mousedown(event(2, 2, 0, 0));
            windowHandlers.blur();
            windowHandlers.mousemove(event(2, 2, 20, 0));
            check(map.getBearing() === 48, 'drag continued after focus loss');
            canvasHandlers.mousedown(event(2, 2, 0, 0));
            const nextLeft = event(0, 1, 0, 0);
            canvasHandlers.mousedown(nextLeft);
            windowHandlers.mousemove(event(0, 1, 20, 0));
            check(!nextLeft.stopped && map.getBearing() === 48, 'new left drag did not cancel right drag');
            true;
            "#
        );
        let result = context.evaluate(&code).unwrap();
        assert!(context.exception().is_none(), "{:?}", context.exception());
        assert!(result.to_boolean());
    }

    #[test]
    fn maps_valid_locations_and_skips_unusable_ones() {
        let crimes = vec![
            crime_with_location(json!({
                "latitude": "52.6", "longitude": "-1.1",
                "street": {"id": 1, "name": "High Street"}
            })),
            crime_with_location(serde_json::Value::Null),
            crime_with_location(json!({
                "latitude": "NaN", "longitude": "-1.1",
                "street": {"id": 2, "name": "Unknown"}
            })),
            crime_with_location(json!({
                "latitude": "91", "longitude": "0",
                "street": {"id": 3, "name": "Unknown"}
            })),
        ];
        let features = crime_features(&crimes);
        assert_eq!(features.len(), 1);
        assert_eq!(features[0]["geometry"]["coordinates"], json!([-1.1, 52.6]));
        assert_eq!(
            features[0]["properties"]["description"],
            "anti social behaviour · 2024-01 · High Street"
        );
    }

    #[test]
    fn validates_and_closes_neighbourhood_boundaries() {
        let points = |coordinates: &[(&str, &str)]| {
            coordinates
                .iter()
                .map(|(latitude, longitude)| uk_police_api::LatLng {
                    latitude: (*latitude).into(),
                    longitude: (*longitude).into(),
                })
                .collect::<Vec<_>>()
        };
        let triangle = points(&[("52", "-1"), ("53", "-1"), ("53", "-2")]);
        let feature = boundary_feature("Example", &triangle).unwrap();
        assert_eq!(
            feature["geometry"]["coordinates"],
            json!([[[-1.0, 52.0], [-1.0, 53.0], [-2.0, 53.0], [-1.0, 52.0]]])
        );
        assert_eq!(feature["properties"]["name"], "Example");
        let closed = points(&[("52", "-1"), ("53", "-1"), ("53", "-2"), ("52", "-1")]);
        assert_eq!(boundary_feature("Example", &closed).unwrap(), feature);
        assert!(boundary_feature("Empty", &[]).is_err());
        assert!(
            boundary_feature("Duplicate", &points(&[("1", "1"), ("2", "2"), ("1", "1")])).is_err()
        );
        assert!(
            boundary_feature("Invalid", &points(&[("1", "1"), ("2", "2"), ("NaN", "3")])).is_err()
        );
    }

    #[test]
    fn retries_rate_limited_neighbourhood_requests() {
        assert_eq!(retry_delay(r#"{"retry_after": 2}"#), 2);
        assert_eq!(retry_delay("{}"), 30);
        let current = AtomicU64::new(1);
        let attempts = AtomicUsize::new(0);
        let (sender, receiver) = mpsc::channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(police_request(
            || async {
                if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                    Err(uk_police_api::Error::Api {
                        status: 429,
                        body: r#"{"retry_after": 1}"#.into(),
                    })
                } else {
                    Ok(42)
                }
            },
            &current,
            1,
            &sender,
        ));
        assert_eq!(result.unwrap(), 42);
        assert!(matches!(
            receiver.try_recv(),
            Ok(BoundaryUpdate::RateLimited(1))
        ));
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        current.store(2, Ordering::Relaxed);
        let cancelled = runtime.block_on(police_request(
            || async {
                attempts.fetch_add(1, Ordering::Relaxed);
                Ok::<_, uk_police_api::Error>(42)
            },
            &current,
            1,
            &sender,
        ));
        assert!(cancelled.is_err());
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn validates_coordinates_and_month() {
        assert_eq!(parse_query(" 52.6 ", "-1.1", ""), Ok((52.6, -1.1, None)));
        assert_eq!(
            parse_query("0", "0", "2024-01"),
            Ok((0.0, 0.0, Some("2024-01".into())))
        );
        for (lat, lng, date) in [
            ("NaN", "0", ""),
            ("91", "0", ""),
            ("0", "-181", ""),
            ("0", "0", "2024-00"),
            ("0", "0", "2024-13"),
            ("0", "0", "2024-1"),
            ("0", "0", "0000-01"),
            ("0", "0", "2024-月"),
        ] {
            assert!(parse_query(lat, lng, date).is_err());
        }
    }
}
