use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, Button, Entry, Label, ListBox, Orientation,
    ScrolledWindow,
};
use std::sync::mpsc;
use uk_police_api::{Area, Client, Coordinate};

const APP_ID: &str = "io.github.mikaeldui.TheOldBill";

fn main() -> glib::ExitCode {
    let app = Application::builder().application_id(APP_ID).build();
    app.connect_activate(build_ui);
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

fn build_ui(app: &Application) {
    let window = ApplicationWindow::builder()
        .application(app)
        .title("The Old Bill")
        .default_width(760)
        .default_height(600)
        .build();
    let content = GtkBox::new(Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    let intro = Label::new(Some("Explore street-level crime near a location"));
    intro.set_xalign(0.0);
    intro.add_css_class("title-2");
    content.append(&intro);
    let help = Label::new(Some(
        "Enter coordinates and an optional month. Locations are approximate.",
    ));
    help.set_xalign(0.0);
    help.set_wrap(true);
    content.append(&help);

    let fields = GtkBox::new(Orientation::Horizontal, 8);
    let latitude = Entry::builder()
        .placeholder_text("Latitude")
        .text("52.629729")
        .hexpand(true)
        .build();
    let longitude = Entry::builder()
        .placeholder_text("Longitude")
        .text("-1.131592")
        .hexpand(true)
        .build();
    let month = Entry::builder()
        .placeholder_text("Month (YYYY-MM)")
        .hexpand(true)
        .build();
    fields.append(&latitude);
    fields.append(&longitude);
    fields.append(&month);
    content.append(&fields);
    let search = Button::with_label("Search crimes");
    content.append(&search);

    let status = Label::new(Some("Ready. The default coordinates are in Leicester."));
    status.set_xalign(0.0);
    status.set_wrap(true);
    content.append(&status);
    let results = ListBox::new();
    results.set_selection_mode(gtk4::SelectionMode::None);
    let scroll = ScrolledWindow::builder()
        .vexpand(true)
        .child(&results)
        .build();
    content.append(&scroll);
    window.set_child(Some(&content));
    window.present();

    search.connect_clicked(move |button| {
        let (lat, lng, date) = match parse_query(&latitude.text(), &longitude.text(), &month.text())
        {
            Ok(query) => query,
            Err(error) => {
                status.set_text(error);
                return;
            }
        };
        while let Some(child) = results.first_child() {
            results.remove(&child);
        }
        button.set_sensitive(false);
        status.set_text("Loading crime data…");
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
                .and_then(|runtime| {
                    runtime.block_on(async {
                        let area = Area::Point(Coordinate { lat, lng });
                        Client::new()
                            .street_level_crimes("all-crime", &area, date.as_deref())
                            .await
                            .map_err(|error| error.to_string())
                    })
                });
            let _ = sender.send(result);
        });

        let status = status.clone();
        let results = results.clone();
        let button = button.clone();
        glib::MainContext::default().spawn_local(async move {
            let response = loop {
                match receiver.try_recv() {
                    Ok(response) => break response,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        break Err("The search stopped unexpectedly.".to_string());
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        glib::timeout_future(std::time::Duration::from_millis(100)).await
                    }
                }
            };
            button.set_sensitive(true);
            match response {
                Ok(crimes) => {
                    status.set_text(&format!(
                        "{} crimes found. Locations are approximate.",
                        crimes.len()
                    ));
                    for crime in crimes {
                        let location = crime
                            .location
                            .map(|location| {
                                format!(
                                    "{} ({}, {})",
                                    location.street.name, location.latitude, location.longitude
                                )
                            })
                            .unwrap_or_else(|| "Location unavailable".to_string());
                        let label = Label::new(Some(&format!(
                            "{}  ·  {}\n{}",
                            crime.category.replace('-', " "),
                            crime.month,
                            location
                        )));
                        label.set_xalign(0.0);
                        label.set_wrap(true);
                        label.set_margin_top(8);
                        label.set_margin_bottom(8);
                        label.set_margin_start(8);
                        label.set_margin_end(8);
                        results.append(&label);
                    }
                }
                Err(error) => status.set_text(&format!("Could not load crime data: {error}")),
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::parse_query;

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
