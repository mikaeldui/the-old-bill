use crate::{
    MapData, cache, crime_features, location, parse_query, run_map_script, search,
    start_neighbourhood_load, update_map, update_map_data,
};
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    ApplicationWindow, Box as GtkBox, Button, CheckButton, Entry, Label, ListBox, MenuButton,
    Orientation, Overlay, Popover, Revealer, ScrolledWindow, ToggleButton,
};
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
use uk_police_api::{Area, Client, Coordinate, Location, Outcome, StopAndSearch};
use webkit6::prelude::*;
use webkit6::{LoadEvent, WebView};

#[derive(Clone, Copy)]
enum Layer {
    Crimes,
    Outcomes,
    Stops,
}

impl Layer {
    fn index(self) -> usize {
        match self {
            Self::Crimes => 0,
            Self::Outcomes => 1,
            Self::Stops => 2,
        }
    }
    fn id(self) -> &'static str {
        match self {
            Self::Crimes => "crimes",
            Self::Outcomes => "outcomes",
            Self::Stops => "stops",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Crimes => "Crimes",
            Self::Outcomes => "Outcomes",
            Self::Stops => "Stop and search",
        }
    }
}

fn point(location: Option<&Location>, description: String) -> Option<Value> {
    let location = location?;
    let (lat, lng, _) = parse_query(&location.latitude, &location.longitude, "").ok()?;
    Some(json!({
        "type": "Feature", "geometry": {"type": "Point", "coordinates": [lng, lat]},
        "properties": {"description": description}
    }))
}

struct LayerData {
    features: Vec<Value>,
    total: usize,
    note: Option<String>,
    crime_list: Option<String>,
}

async fn load_layer(layer: Layer, lat: f64, lng: f64) -> Result<LayerData, String> {
    let client = Client::new();
    let cache = cache::Cache::new();
    let area = Area::Point(Coordinate { lat, lng });
    let key = format!("{}:{lat}:{lng}", layer.id());
    match layer {
        Layer::Crimes => {
            let response = cache
                .fetch(&key, async {
                    tokio::time::timeout(
                        Duration::from_secs(8),
                        client.street_level_crimes("all-crime", &area, None),
                    )
                    .await
                    .map_err(|_| cache::Failure::timeout())?
                    .map_err(cache::Failure::from)
                })
                .await
                .map_err(|error| error.message)?;
            Ok(LayerData {
                total: response.data.len(),
                features: crime_features(&response.data),
                crime_list: Some(
                    response
                        .data
                        .iter()
                        .map(|crime| {
                            let location = crime
                                .location
                                .as_ref()
                                .map(|location| {
                                    format!(
                                        "{} ({}, {})",
                                        location.street.name, location.latitude, location.longitude
                                    )
                                })
                                .unwrap_or_else(|| "Location unavailable".into());
                            format!(
                                "{} · {}\n{location}",
                                crime.category.replace('-', " "),
                                crime.month
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                ),
                note: response.note,
            })
        }
        Layer::Outcomes => {
            let response = cache
                .fetch(&key, async {
                    tokio::time::timeout(
                        Duration::from_secs(8),
                        client.street_level_outcomes(&area, None),
                    )
                    .await
                    .map_err(|_| cache::Failure::timeout())?
                    .map_err(cache::Failure::from)
                })
                .await
                .map_err(|error| error.message)?;
            let features = response
                .data
                .iter()
                .filter_map(|outcome: &Outcome| {
                    let street = outcome
                        .crime
                        .location
                        .as_ref()
                        .map(|location| location.street.name.as_str())
                        .unwrap_or("Location unavailable");
                    point(
                        outcome.crime.location.as_ref(),
                        format!("{} · {} · {}", outcome.category.name, outcome.date, street),
                    )
                })
                .collect();
            Ok(LayerData {
                total: response.data.len(),
                features,
                crime_list: None,
                note: response.note,
            })
        }
        Layer::Stops => {
            let response = cache
                .fetch(&key, async {
                    tokio::time::timeout(Duration::from_secs(8), client.stops_street(&area, None))
                        .await
                        .map_err(|_| cache::Failure::timeout())?
                        .map_err(cache::Failure::from)
                })
                .await
                .map_err(|error| error.message)?;
            let features = response
                .data
                .iter()
                .filter_map(|stop: &StopAndSearch| {
                    let description = format!(
                        "{} · {} · {}",
                        stop.datetime.as_deref().unwrap_or("Date unavailable"),
                        stop.object_of_search
                            .as_deref()
                            .unwrap_or("Object unavailable"),
                        stop.outcome.as_deref().unwrap_or("Outcome unavailable")
                    );
                    point(stop.location.as_ref(), description)
                })
                .collect();
            Ok(LayerData {
                total: response.data.len(),
                features,
                crime_list: None,
                note: response.note,
            })
        }
    }
}

fn background<T, F>(future: F, callback: impl FnOnce(Result<T, String>) + 'static)
where
    T: Send + 'static,
    F: Future<Output = Result<T, String>> + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
            .and_then(|runtime| runtime.block_on(future));
        let _ = sender.send(result);
    });
    glib::MainContext::default().spawn_local(async move {
        let result = loop {
            match receiver.try_recv() {
                Ok(result) => break result,
                Err(mpsc::TryRecvError::Disconnected) => {
                    break Err("Background request stopped unexpectedly.".into());
                }
                Err(mpsc::TryRecvError::Empty) => {
                    glib::timeout_future(Duration::from_millis(100)).await
                }
            }
        };
        callback(result);
    });
}

struct State {
    map: WebView,
    map_ready: Rc<Cell<bool>>,
    data: Rc<RefCell<MapData>>,
    buttons: [CheckButton; 3],
    neighbourhoods: CheckButton,
    layer_status: [Label; 3],
    boundary_status: Label,
    map_status: Label,
    location_status: Label,
    results: ListBox,
    result_status: Label,
    index_status: Label,
    details: Label,
    view_crimes: Button,
    crime_list: RefCell<Option<String>>,
    index: RefCell<Vec<search::Item>>,
    index_started: Cell<bool>,
    query: RefCell<String>,
    layer_generation: [Cell<u64>; 3],
    boundary_generation: Arc<AtomicU64>,
    detail_generation: Cell<u64>,
    user_interacted: Cell<bool>,
}

impl State {
    fn set_layer_visibility(&self, layer: Layer, visible: bool) {
        if self.map_ready.get() {
            run_map_script(
                &self.map,
                &format!(
                    "setDataLayerVisibility({}, {});",
                    json!(layer.id()),
                    visible
                ),
                &self.map_status,
            );
        }
    }

    fn load_layer(self: &Rc<Self>, layer: Layer) {
        let index = layer.index();
        let generation = self.layer_generation[index].get() + 1;
        self.layer_generation[index].set(generation);
        if !self.buttons[index].is_active() {
            self.layer_status[index].set_text(&format!("{} layer is off.", layer.label()));
            return;
        }
        self.layer_status[index].set_text(&format!("Loading {}…", layer.label().to_lowercase()));
        let data = self.data.borrow();
        let (lat, lng) = (data.lat, data.lng);
        drop(data);
        let weak = Rc::downgrade(self);
        background(load_layer(layer, lat, lng), move |result| {
            let Some(state) = weak.upgrade() else {
                return;
            };
            if state.layer_generation[index].get() != generation
                || !state.buttons[index].is_active()
            {
                return;
            }
            match result {
                Ok(result) => {
                    let unmapped = result.total - result.features.len();
                    let note = result
                        .note
                        .clone()
                        .map(|note| format!(" {note}."))
                        .unwrap_or_default();
                    state.layer_status[index].set_text(&format!(
                        "{}: {} records, {unmapped} unmapped.{note}",
                        layer.label(),
                        result.total
                    ));
                    if let Some(list) = result.crime_list {
                        let heading = format!(
                            "{} crimes; {unmapped} unmapped. Locations are approximate.{note}",
                            result.total
                        );
                        *state.crime_list.borrow_mut() = Some(format!("{heading}\n\n{list}"));
                        state.view_crimes.set_sensitive(true);
                    }
                    let mut data = state.data.borrow_mut();
                    match layer {
                        Layer::Crimes => data.crimes = result.features,
                        Layer::Outcomes => data.outcomes = result.features,
                        Layer::Stops => data.stops = result.features,
                    }
                    if state.map_ready.get() {
                        update_map_data(&state.map, &data, &state.map_status);
                    }
                }
                Err(error) => state.layer_status[index].set_text(&format!(
                    "Could not load {}: {error}",
                    layer.label().to_lowercase()
                )),
            }
        });
    }

    fn load_boundaries(&self) {
        self.boundary_generation.fetch_add(1, Ordering::Relaxed);
        self.data.borrow_mut().neighbourhoods.clear();
        if self.map_ready.get() {
            run_map_script(
                &self.map,
                &format!(
                    "setNeighbourhoodVisibility({});",
                    self.neighbourhoods.is_active()
                ),
                &self.map_status,
            );
            run_map_script(&self.map, "clearNeighbourhoods();", &self.map_status);
        }
        if self.neighbourhoods.is_active() {
            let data = self.data.borrow();
            start_neighbourhood_load(
                data.lat,
                data.lng,
                self.boundary_generation.clone(),
                &self.boundary_status,
                &self.map,
                self.data.clone(),
                self.map_ready.clone(),
                &self.map_status,
            );
        } else {
            self.boundary_status.set_text("Neighbourhood layer is off.");
        }
    }

    fn move_to(self: &Rc<Self>, lat: f64, lng: f64) {
        self.view_crimes.set_sensitive(false);
        self.crime_list.borrow_mut().take();
        {
            let mut data = self.data.borrow_mut();
            *data = MapData {
                lat,
                lng,
                ..Default::default()
            };
            if self.map_ready.get() {
                update_map(&self.map, &data, &self.map_status);
            }
        }
        self.load_boundaries();
        for layer in [Layer::Crimes, Layer::Outcomes, Layer::Stops] {
            self.load_layer(layer);
        }
    }

    fn show_results(self: &Rc<Self>) {
        while let Some(child) = self.results.first_child() {
            self.results.remove(&child);
        }
        let query = self.query.borrow();
        if query.is_empty() {
            self.result_status
                .set_text("Enter a force or neighbourhood name.");
            return;
        }
        let index = self.index.borrow();
        let matching: Vec<_> = index.iter().filter(|item| item.matches(&query)).collect();
        self.result_status.set_text(&format!(
            "{} matches{}.",
            matching.len(),
            if matching.len() > 200 {
                " (first 200 shown)"
            } else {
                ""
            }
        ));
        for item in matching.into_iter().take(200) {
            let button = Button::with_label(&item.label());
            button.set_hexpand(true);
            let item = item.clone();
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.select(item.clone());
                }
            });
            self.results.append(&button);
        }
    }

    fn select(self: &Rc<Self>, item: search::Item) {
        self.user_interacted.set(true);
        let generation = self.detail_generation.get() + 1;
        self.detail_generation.set(generation);
        self.details.set_text(&format!("Loading {}…", item.label()));
        let weak = Rc::downgrade(self);
        background(
            async move { Ok(search::detail(item).await) },
            move |result| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                if state.detail_generation.get() != generation {
                    return;
                }
                match result {
                    Ok(detail) => {
                        state.details.set_text(&detail.text);
                        if let Some((lat, lng)) = detail.centre {
                            state.move_to(lat, lng);
                        }
                    }
                    Err(error) => state
                        .details
                        .set_text(&format!("Could not load details: {error}")),
                }
            },
        );
    }

    fn search(self: &Rc<Self>, query: &str) {
        self.user_interacted.set(true);
        *self.query.borrow_mut() = query.trim().to_owned();
        self.show_results();
        if query.trim().is_empty() || self.index_started.replace(true) {
            return;
        }
        self.index.borrow_mut().clear();
        self.show_results();
        self.index_status
            .set_text("Loading forces and neighbourhoods…");
        let (sender, receiver) = mpsc::channel();
        search::start_index(sender);
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            loop {
                let Some(state) = weak.upgrade() else {
                    break;
                };
                match receiver.try_recv() {
                    Ok(search::IndexUpdate::Items(items)) => {
                        state.index.borrow_mut().extend(items);
                        state.show_results();
                    }
                    Ok(search::IndexUpdate::Progress(message)) => {
                        state.index_status.set_text(&message)
                    }
                    Ok(search::IndexUpdate::Finished {
                        message,
                        incomplete,
                    }) => {
                        state.index_status.set_text(&message);
                        if incomplete {
                            state.index_started.set(false);
                        }
                        break;
                    }
                    Ok(search::IndexUpdate::Failed(error)) => {
                        state
                            .index_status
                            .set_text(&format!("Could not load search index: {error}"));
                        state.index_started.set(false);
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        state
                            .index_status
                            .set_text("Search index loading stopped unexpectedly.");
                        state.index_started.set(false);
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        drop(state);
                        glib::timeout_future(Duration::from_millis(100)).await;
                    }
                }
            }
        });
    }
}

fn status_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    label.set_max_width_chars(32);
    label
}

pub fn build_ui(app: &adw::Application) {
    let window = ApplicationWindow::builder()
        .application(app)
        .title("The Old Bill")
        .default_width(1100)
        .default_height(720)
        .build();
    let css = gtk4::CssProvider::new();
    css.load_from_data(
        ".search-panel { background-color: @window_bg_color; border-radius: 12px; }",
    );
    gtk4::style_context_add_provider_for_display(
        &gtk4::prelude::WidgetExt::display(&window),
        &css,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let map = WebView::new();
    map.set_hexpand(true);
    map.set_vexpand(true);
    let overlay = Overlay::new();
    overlay.set_child(Some(&map));
    let sidebar = GtkBox::new(Orientation::Vertical, 8);
    sidebar.set_halign(gtk4::Align::Start);
    sidebar.set_valign(gtk4::Align::Fill);
    sidebar.set_margin_top(12);
    sidebar.set_margin_bottom(12);
    sidebar.set_margin_start(12);
    sidebar.set_size_request(320, -1);
    let header = GtkBox::new(Orientation::Horizontal, 8);
    let toggle = ToggleButton::with_label("Hide search");
    toggle.add_css_class("suggested-action");
    toggle.set_active(true);
    header.append(&toggle);
    let crimes = CheckButton::with_label("Crimes");
    crimes.set_active(true);
    let outcomes = CheckButton::with_label("Outcomes");
    let neighbourhoods = CheckButton::with_label("Neighbourhoods");
    let stops = CheckButton::with_label("Stop and search");
    let layer_box = GtkBox::new(Orientation::Vertical, 8);
    layer_box.set_margin_top(12);
    layer_box.set_margin_bottom(12);
    layer_box.set_margin_start(12);
    layer_box.set_margin_end(12);
    for button in [&crimes, &outcomes, &neighbourhoods, &stops] {
        layer_box.append(button);
    }
    let popover = Popover::new();
    popover.set_child(Some(&layer_box));
    let layers = MenuButton::builder()
        .label("Layers")
        .popover(&popover)
        .build();
    header.append(&layers);
    sidebar.append(&header);
    let revealer = Revealer::new();
    revealer.set_reveal_child(true);
    revealer.set_vexpand(true);
    let panel = GtkBox::new(Orientation::Vertical, 8);
    panel.add_css_class("search-panel");
    panel.set_margin_top(0);
    panel.set_margin_bottom(0);
    panel.set_margin_start(0);
    panel.set_margin_end(0);
    let inner = GtkBox::new(Orientation::Vertical, 8);
    inner.set_margin_top(16);
    inner.set_margin_bottom(16);
    inner.set_margin_start(16);
    inner.set_margin_end(16);
    panel.append(&inner);
    panel.set_vexpand(true);
    revealer.set_child(Some(&panel));
    sidebar.append(&revealer);
    overlay.add_overlay(&sidebar);
    let sidebar_for_toggle = sidebar.clone();
    toggle.connect_toggled(move |button| {
        revealer.set_reveal_child(button.is_active());
        sidebar_for_toggle.set_valign(if button.is_active() {
            gtk4::Align::Fill
        } else {
            gtk4::Align::Start
        });
        sidebar_for_toggle.set_size_request(if button.is_active() { 320 } else { -1 }, -1);
        button.set_label(if button.is_active() {
            "Hide search"
        } else {
            "Show search"
        });
    });
    let intro = status_label("Explore street-level crime");
    intro.add_css_class("title-2");
    inner.append(&intro);
    let entry = Entry::builder()
        .placeholder_text("Force or neighbourhood")
        .hexpand(true)
        .build();
    inner.append(&entry);
    let search_button = Button::with_label("Search");
    inner.append(&search_button);
    let index_status = status_label("Search to load forces and neighbourhoods.");
    inner.append(&index_status);
    let result_status = status_label("Enter a force or neighbourhood name.");
    inner.append(&result_status);
    let results = ListBox::new();
    results.set_selection_mode(gtk4::SelectionMode::None);
    let result_scroll = ScrolledWindow::builder()
        .vexpand(true)
        .min_content_height(90)
        .child(&results)
        .build();
    inner.append(&result_scroll);
    let details = status_label("Select a result for details.");
    details.set_selectable(true);
    let detail_scroll = ScrolledWindow::builder()
        .vexpand(true)
        .min_content_height(90)
        .child(&details)
        .build();
    inner.append(&detail_scroll);
    let view_crimes = Button::with_label("View crime results");
    view_crimes.set_sensitive(false);
    inner.append(&view_crimes);
    let layer_status = [
        status_label("Loading crimes…"),
        status_label("Outcomes layer is off."),
        status_label("Stop and search layer is off."),
    ];
    for label in &layer_status {
        inner.append(label);
    }
    let boundary_status = status_label("Neighbourhood layer is off.");
    inner.append(&boundary_status);
    let location_status = status_label("Checking device location…");
    inner.append(&location_status);
    let map_status = status_label("");
    inner.append(&map_status);
    let map_controls = GtkBox::new(Orientation::Vertical, 0);
    map_controls.add_css_class("linked");
    map_controls.set_halign(gtk4::Align::End);
    map_controls.set_valign(gtk4::Align::Start);
    map_controls.set_margin_top(12);
    map_controls.set_margin_end(12);
    map_controls.set_sensitive(false);
    for (icon, label, script) in [
        ("zoom-in-symbolic", "Zoom in", "map.zoomIn();"),
        ("zoom-out-symbolic", "Zoom out", "map.zoomOut();"),
        (
            "view-refresh-symbolic",
            "Reset map orientation and tilt",
            "map.resetNorthPitch();",
        ),
    ] {
        let button = Button::from_icon_name(icon);
        button.set_tooltip_text(Some(label));
        button.update_property(&[gtk4::accessible::Property::Label(label)]);
        let map = map.clone();
        let status = map_status.clone();
        button.connect_clicked(move |_| run_map_script(&map, script, &status));
        map_controls.append(&button);
    }
    overlay.add_overlay(&map_controls);
    let state = Rc::new(State {
        map: map.clone(),
        map_ready: Rc::new(Cell::new(false)),
        data: Rc::new(RefCell::new(MapData {
            lat: 52.629729,
            lng: -1.131592,
            ..Default::default()
        })),
        buttons: [crimes.clone(), outcomes.clone(), stops.clone()],
        neighbourhoods: neighbourhoods.clone(),
        layer_status,
        boundary_status,
        map_status,
        location_status,
        results,
        result_status,
        index_status,
        details,
        view_crimes: view_crimes.clone(),
        crime_list: RefCell::new(None),
        index: RefCell::new(Vec::new()),
        index_started: Cell::new(false),
        query: RefCell::new(String::new()),
        layer_generation: [Cell::new(0), Cell::new(0), Cell::new(0)],
        boundary_generation: Arc::new(AtomicU64::new(0)),
        detail_generation: Cell::new(0),
        user_interacted: Cell::new(false),
    });
    let weak = Rc::downgrade(&state);
    view_crimes.connect_clicked(move |_| {
        if let Some(state) = weak.upgrade() {
            state
                .detail_generation
                .set(state.detail_generation.get() + 1);
            if let Some(crimes) = state.crime_list.borrow().as_ref() {
                state.details.set_text(crimes);
            }
        }
    });
    let weak = Rc::downgrade(&state);
    entry.connect_changed(move |_| {
        if let Some(state) = weak.upgrade() {
            state.user_interacted.set(true);
        }
    });
    let weak = Rc::downgrade(&state);
    let entry_for_search = entry.clone();
    search_button.connect_clicked(move |_| {
        if let Some(state) = weak.upgrade() {
            state.search(&entry_for_search.text());
        }
    });
    let button_for_entry = search_button.clone();
    entry.connect_activate(move |_| button_for_entry.emit_clicked());
    for layer in [Layer::Crimes, Layer::Outcomes, Layer::Stops] {
        let weak = Rc::downgrade(&state);
        state.buttons[layer.index()].connect_toggled(move |button| {
            if let Some(state) = weak.upgrade() {
                state.set_layer_visibility(layer, button.is_active());
                state.load_layer(layer);
            }
        });
    }
    let weak = Rc::downgrade(&state);
    neighbourhoods.connect_toggled(move |_| {
        if let Some(state) = weak.upgrade() {
            state.load_boundaries();
        }
    });
    let style = adw::StyleManager::default();
    let weak = Rc::downgrade(&state);
    let style_for_load = style.clone();
    let controls_for_load = map_controls.clone();
    let load_failed = Rc::new(Cell::new(false));
    let failed_for_load = load_failed.clone();
    map.connect_load_changed(move |map, event| {
        let Some(state) = weak.upgrade() else {
            return;
        };
        if event == LoadEvent::Started {
            failed_for_load.set(false);
            state.map_ready.set(false);
            controls_for_load.set_sensitive(false);
        } else if event == LoadEvent::Finished && !failed_for_load.get() {
            state.map_ready.set(true);
            controls_for_load.set_sensitive(true);
            update_map(map, &state.data.borrow(), &state.map_status);
            for layer in [Layer::Crimes, Layer::Outcomes, Layer::Stops] {
                state.set_layer_visibility(layer, state.buttons[layer.index()].is_active());
            }
            run_map_script(
                map,
                &format!(
                    "setNeighbourhoodVisibility({});",
                    state.neighbourhoods.is_active()
                ),
                &state.map_status,
            );
            run_map_script(
                map,
                &format!("updateMapTheme({});", style_for_load.is_dark()),
                &state.map_status,
            );
        }
    });
    let weak = Rc::downgrade(&state);
    style.connect_dark_notify(move |style| {
        if let Some(state) = weak.upgrade()
            && state.map_ready.get()
        {
            run_map_script(
                &state.map,
                &format!("updateMapTheme({});", style.is_dark()),
                &state.map_status,
            );
        }
    });
    let weak = Rc::downgrade(&state);
    let controls_for_failure = map_controls.clone();
    map.connect_load_failed(move |_, _, _, error| {
        load_failed.set(true);
        controls_for_failure.set_sensitive(false);
        if let Some(state) = weak.upgrade() {
            state.map_ready.set(false);
            state
                .map_status
                .set_text(&format!("Could not load the map: {error}"));
        }
        false
    });
    let html = include_str!("map.html")
        .replace(
            "{{MAP_CSS}}",
            include_str!("vendor/maplibre/maplibre-gl.css"),
        )
        .replace(
            "{{MAP_LIBRARY}}",
            include_str!("vendor/maplibre/maplibre-gl.js"),
        );
    map.load_html(&html, None);
    window.set_child(Some(&overlay));
    window.present();
    state.move_to(52.629729, -1.131592);
    let weak = Rc::downgrade(&state);
    glib::MainContext::default().spawn_local(async move {
        let position = location::current_position().await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        match position {
            Ok((lat, lng)) if location::in_uk(lat, lng) => {
                if !state.user_interacted.get() {
                    state.location_status.set_text("Using device location.");
                    state.move_to(lat, lng);
                } else {
                    state
                        .location_status
                        .set_text("Device location available; keeping your selection.");
                }
            }
            Ok(_) => state
                .location_status
                .set_text("Device location is outside the UK; keeping the current location."),
            Err(error) => state.location_status.set_text(&format!(
                "Device location unavailable: {error}. Keeping the current location."
            )),
        }
    });
    // Keep the controller alive for the lifetime of the window.
    let controller = RefCell::new(Some(state));
    window.connect_destroy(move |_| {
        controller.borrow_mut().take();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn point_skips_invalid_locations() {
        assert!(point(None, "missing".into()).is_none());
        let location = Location {
            latitude: "NaN".into(),
            longitude: "-1".into(),
            street: uk_police_api::Street {
                id: 1,
                name: "Test".into(),
            },
        };
        assert!(point(Some(&location), "invalid".into()).is_none());
    }

    #[test]
    #[ignore = "requires the live UK Police API"]
    fn live_layers_and_selected_details() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let expect_cached = std::env::var_os("OLD_BILL_EXPECT_CACHED").is_some();
            for layer in [Layer::Crimes, Layer::Outcomes, Layer::Stops] {
                let result = load_layer(layer, 52.629729, -1.131592)
                    .await
                    .unwrap_or_else(|error| panic!("{}: {error}", layer.label()));
                assert!(result.total >= result.features.len());
                if expect_cached {
                    assert!(
                        result
                            .note
                            .as_deref()
                            .is_some_and(|note| note.contains("cached"))
                    );
                }
            }
            let force = uk_police_api::Force {
                id: "leicestershire".into(),
                name: "Leicestershire Police".into(),
            };
            let detail = search::detail(search::Item::Force(force.clone())).await;
            assert!(detail.text.contains("Senior officers"));
            assert!(!detail.text.contains("Unavailable:"), "{}", detail.text);
            if expect_cached {
                assert!(detail.text.contains("cached"));
            }
            let detail = search::detail(search::Item::Neighbourhood {
                force,
                neighbourhood: uk_police_api::Neighbourhood {
                    id: "NC04".into(),
                    name: "City Centre".into(),
                },
            })
            .await;
            for section in ["Team", "Events", "Priorities"] {
                assert!(detail.text.contains(section));
            }
            assert!(!detail.text.contains("Unavailable:"), "{}", detail.text);
            assert!(detail.centre.is_some());
            if expect_cached {
                assert!(detail.text.contains("cached"));
            }
        });
    }
}
