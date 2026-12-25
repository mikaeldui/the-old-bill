use crate::cache::Cache;
use serde::{Serialize, de::DeserializeOwned};
use std::future::Future;
use std::sync::mpsc::Sender;
use std::time::Duration;
use uk_police_api::{
    Client, ContactDetails, Force, ForceDetail, Neighbourhood, NeighbourhoodDetail,
    NeighbourhoodEvent, NeighbourhoodPriority, SeniorOfficer,
};

#[derive(Clone, Debug)]
pub enum Item {
    Force(Force),
    Neighbourhood {
        force: Force,
        neighbourhood: Neighbourhood,
    },
}

impl Item {
    pub fn label(&self) -> String {
        match self {
            Self::Force(force) => format!("Force · {}", force.name),
            Self::Neighbourhood {
                force,
                neighbourhood,
            } => format!("Neighbourhood · {}\n{}", neighbourhood.name, force.name),
        }
    }

    pub fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        match self {
            Self::Force(force) => force.name.to_lowercase().contains(&query),
            Self::Neighbourhood { neighbourhood, .. } => {
                neighbourhood.name.to_lowercase().contains(&query)
            }
        }
    }
}

pub enum IndexUpdate {
    Items(Vec<Item>),
    Progress(String),
    Finished { message: String, incomplete: bool },
    Failed(String),
}

async fn get<T, F>(
    cache: &Cache,
    offline: &mut bool,
    key: &str,
    request: F,
) -> Result<(T, Option<String>), String>
where
    T: Serialize + DeserializeOwned,
    F: Future<Output = Result<T, uk_police_api::Error>>,
{
    if *offline {
        return cache
            .cached(key)
            .map(|data| (data, Some("Using cached data".into())));
    }
    let response = cache
        .fetch(key, async {
            tokio::time::timeout(Duration::from_secs(8), request)
                .await
                .map_err(|_| crate::cache::Failure::timeout())?
                .map_err(crate::cache::Failure::from)
        })
        .await
        .map_err(|error| {
            *offline |= error.offline;
            error.message
        })?;
    *offline |= response.offline;
    Ok((response.data, response.note))
}

pub fn start_index(sender: Sender<IndexUpdate>) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = sender.send(IndexUpdate::Failed(error.to_string()));
                return;
            }
        };
        runtime.block_on(async move {
            let client = Client::new();
            let cache = Cache::new();
            let mut offline = false;
            let (forces, note) = match get(&cache, &mut offline, "forces", client.forces()).await {
                Ok(value) => value,
                Err(error) => {
                    let _ = sender.send(IndexUpdate::Failed(error));
                    return;
                }
            };
            if sender
                .send(IndexUpdate::Items(
                    forces.iter().cloned().map(Item::Force).collect(),
                ))
                .is_err()
            {
                return;
            }
            let mut unavailable = 0;
            let mut first_error = None;
            let mut warning = note;
            let total = forces.len();
            for (index, force) in forces.into_iter().enumerate() {
                let result = get(
                    &cache,
                    &mut offline,
                    &format!("neighbourhoods:{}", force.id),
                    client.neighbourhoods(&force.id),
                )
                .await;
                match result {
                    Ok((neighbourhoods, note)) => {
                        if note.is_some() {
                            warning = note;
                        }
                        let items = neighbourhoods
                            .into_iter()
                            .map(|neighbourhood| Item::Neighbourhood {
                                force: force.clone(),
                                neighbourhood,
                            })
                            .collect();
                        if sender.send(IndexUpdate::Items(items)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        unavailable += 1;
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
                let note = warning.as_deref().unwrap_or("");
                if sender
                    .send(IndexUpdate::Progress(format!(
                        "Neighbourhood index: {}/{total} forces; {unavailable} unavailable. {note}",
                        index + 1
                    )))
                    .is_err()
                {
                    return;
                }
                if !offline {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            let note = warning.as_deref().unwrap_or("");
            let error = first_error
                .map(|error| format!(" First error: {error}"))
                .unwrap_or_default();
            let _ = sender.send(IndexUpdate::Finished {
                message: format!(
                    "Neighbourhood index ready; {unavailable} forces unavailable. {note}{error}"
                ),
                incomplete: unavailable > 0,
            });
        });
    });
}

pub struct Detail {
    pub text: String,
    pub centre: Option<(f64, f64)>,
}

fn plain_text(input: &str) -> String {
    let mut output = String::new();
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '<' {
            let mut tag = String::new();
            for next in chars.by_ref() {
                if next == '>' {
                    break;
                }
                tag.push(next);
            }
            let tag = tag.trim().to_ascii_lowercase();
            if (tag.starts_with("br") || tag == "/p" || tag == "/li") && !output.ends_with('\n') {
                output.push('\n');
            }
        } else if ch == '&' {
            let mut entity = String::new();
            while chars
                .peek()
                .is_some_and(|c| *c != ';' && !c.is_whitespace() && entity.len() < 12)
            {
                entity.push(chars.next().unwrap());
            }
            if chars.peek() == Some(&';') {
                chars.next();
                let decoded = match entity.as_str() {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" => Some('\''),
                    "nbsp" => Some(' '),
                    _ if entity.starts_with("#x") => u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32),
                    _ if entity.starts_with('#') => {
                        entity[1..].parse().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(decoded) = decoded {
                    output.push(decoded);
                } else {
                    output.push('&');
                    output.push_str(&entity);
                    output.push(';');
                }
            } else {
                output.push('&');
                output.push_str(&entity);
            }
        } else {
            output.push(ch);
        }
    }
    output.trim().to_string()
}

fn contact(contact: &ContactDetails) -> String {
    [
        ("Phone", &contact.telephone),
        ("Email", &contact.email),
        ("Website", &contact.web),
        ("Address", &contact.address),
        ("Mobile", &contact.mobile),
    ]
    .into_iter()
    .filter_map(|(name, value)| {
        value
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|value| format!("{name}: {value}"))
    })
    .collect::<Vec<_>>()
    .join("\n")
}

fn section<T>(
    title: &str,
    result: Result<(T, Option<String>), String>,
    render: impl FnOnce(T) -> String,
) -> String {
    match result {
        Ok((data, note)) => format!(
            "{title}{}\n{}\n",
            note.map(|s| format!(" — {s}")).unwrap_or_default(),
            render(data)
        ),
        Err(error) => format!("{title}\nUnavailable: {error}\n"),
    }
}

fn people(people: Vec<SeniorOfficer>) -> String {
    if people.is_empty() {
        return "No information available.".into();
    }
    people
        .into_iter()
        .map(|p| {
            let mut lines = vec![format!("{} · {}", p.name, p.rank)];
            if let Some(bio) = p.bio.filter(|s| !s.is_empty()) {
                lines.push(plain_text(&bio));
            }
            let contact = contact(&p.contact_details);
            if !contact.is_empty() {
                lines.push(contact);
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub async fn detail(item: Item) -> Detail {
    let client = Client::new();
    let cache = Cache::new();
    let mut offline = false;
    let mut centre = None;
    let text = match item {
        Item::Force(force) => {
            let detail = get(
                &cache,
                &mut offline,
                &format!("force:{}", force.id),
                client.force(&force.id),
            )
            .await;
            let officers = get(
                &cache,
                &mut offline,
                &format!("force-people:{}", force.id),
                client.senior_officers(&force.id),
            )
            .await;
            let info = section(&force.name, detail, |detail: ForceDetail| {
                [
                    detail.description.map(|value| plain_text(&value)),
                    detail.telephone.map(|s| format!("Phone: {s}")),
                    detail.url.map(|s| format!("Website: {s}")),
                ]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .chain(detail.engagement_methods.into_iter().filter_map(|method| {
                    method
                        .url
                        .filter(|url| !url.is_empty())
                        .map(|url| format!("{}: {url}", method.title.unwrap_or(method.kind)))
                }))
                .collect::<Vec<_>>()
                .join("\n")
            });
            format!("{info}\n{}", section("Senior officers", officers, people))
        }
        Item::Neighbourhood {
            force,
            neighbourhood,
        } => {
            let id = &neighbourhood.id;
            let base = format!("{}:{}", force.id, id);
            let detail = get(
                &cache,
                &mut offline,
                &format!("neighbourhood:{base}"),
                client.neighbourhood(&force.id, id),
            )
            .await;
            centre = detail.as_ref().ok().and_then(|(detail, _)| {
                let lat = detail.centre.latitude.parse::<f64>().ok()?;
                let lng = detail.centre.longitude.parse::<f64>().ok()?;
                ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lng))
                    .then_some((lat, lng))
            });
            let centre_note = if detail.is_ok() && centre.is_none() {
                "\nThe neighbourhood centre is invalid; the map was not moved.\n"
            } else {
                ""
            };
            let team = get(
                &cache,
                &mut offline,
                &format!("team:{base}"),
                client.neighbourhood_team(&force.id, id),
            )
            .await;
            let events = get(
                &cache,
                &mut offline,
                &format!("events:{base}"),
                client.neighbourhood_events(&force.id, id),
            )
            .await;
            let priorities = get(
                &cache,
                &mut offline,
                &format!("priorities:{base}"),
                client.neighbourhood_priorities(&force.id, id),
            )
            .await;
            let info = section(
                &format!("{} · {}", neighbourhood.name, force.name),
                detail,
                |d: NeighbourhoodDetail| {
                    let mut lines = Vec::new();
                    if let Some(description) = d.description.filter(|s| !s.is_empty()) {
                        lines.push(plain_text(&description));
                    }
                    if let Some(population) = d.population {
                        lines.push(format!("Population: {population}"));
                    }
                    if let Some(url) = d.url_force {
                        lines.push(format!("Website: {url}"));
                    }
                    let contact = contact(&d.contact_details);
                    if !contact.is_empty() {
                        lines.push(contact);
                    }
                    for location in d.locations {
                        lines.push(format!(
                            "Location: {} {}",
                            location.name.unwrap_or_default(),
                            location.address.unwrap_or_default()
                        ));
                    }
                    for link in d.links {
                        lines.push(format!(
                            "Link: {} {}",
                            link.title.unwrap_or_default(),
                            link.url.unwrap_or_default()
                        ));
                    }
                    lines.join("\n")
                },
            );
            let events = section("Events", events, |events: Vec<NeighbourhoodEvent>| {
                if events.is_empty() {
                    return "No events available.".into();
                }
                events
                    .into_iter()
                    .map(|e| {
                        [
                            e.title,
                            e.start_date,
                            e.end_date,
                            e.address,
                            e.description.map(|value| plain_text(&value)),
                        ]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join("\n")
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            });
            let priorities = section(
                "Priorities",
                priorities,
                |priorities: Vec<NeighbourhoodPriority>| {
                    if priorities.is_empty() {
                        return "No priorities available.".into();
                    }
                    priorities
                        .into_iter()
                        .map(|p| {
                            [
                                p.issue.map(|value| plain_text(&value)),
                                p.issue_date,
                                p.action.map(|value| plain_text(&value)),
                                p.action_date,
                            ]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join("\n")
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n")
                },
            );
            format!(
                "{info}{centre_note}\n{}\n{events}\n{priorities}",
                section("Team", team, people)
            )
        }
    };
    Detail { text, centre }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_force_and_neighbourhood_names_case_insensitively() {
        let force = Force {
            id: "leicestershire".into(),
            name: "Leicestershire Police".into(),
        };
        let neighbourhood = Item::Neighbourhood {
            force: force.clone(),
            neighbourhood: Neighbourhood {
                id: "1".into(),
                name: "Abbey".into(),
            },
        };
        assert!(Item::Force(force).matches("LEICESTER"));
        assert!(neighbourhood.matches("abbey"));
        assert!(!neighbourhood.matches("london"));
    }

    #[test]
    fn displays_api_html_as_readable_text() {
        assert_eq!(
            plain_text("<p>Safer &amp; cleaner<br />streets&#33;</p>"),
            "Safer & cleaner\nstreets!"
        );
    }

    #[test]
    #[ignore = "requires the live UK Police API"]
    fn live_force_and_neighbourhood_index() {
        let (sender, receiver) = std::sync::mpsc::channel();
        start_index(sender);
        let mut force_found = false;
        let mut neighbourhood_found = false;
        let mut saw_cached = false;
        loop {
            match receiver.recv_timeout(Duration::from_secs(90)).unwrap() {
                IndexUpdate::Items(items) => {
                    for item in items {
                        match item {
                            Item::Force(force) if force.id == "leicestershire" => {
                                force_found = true
                            }
                            Item::Neighbourhood {
                                force,
                                neighbourhood,
                            } if force.id == "leicestershire" && neighbourhood.id == "NC04" => {
                                neighbourhood_found = true
                            }
                            _ => {}
                        }
                    }
                    if force_found && neighbourhood_found {
                        if std::env::var_os("OLD_BILL_EXPECT_CACHED").is_some() {
                            assert!(saw_cached);
                        }
                        break;
                    }
                }
                IndexUpdate::Progress(message) => saw_cached |= message.contains("cached"),
                IndexUpdate::Finished { message, .. } | IndexUpdate::Failed(message) => {
                    panic!("Expected force and neighbourhood not found: {message}");
                }
            }
        }
    }
}
