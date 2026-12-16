//! Internet radio: stations from the Radio Browser directory, played from the
//! broadcaster's own server.

use async_trait::async_trait;
use serde::Deserialize;
use url::Url;

use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::providers::direct::Direct;
use crate::types::{EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::Radio;
/// Resolves to all servers of the directory.
const API: &str = "https://all.api.radio-browser.info/json";
const PAGE: &str = "https://www.radio-browser.info/history/";
/// The directory asks its users to say who they are.
const AGENT: &str = concat!("resonare/", env!("CARGO_PKG_VERSION"));
const MAX_HITS: usize = 100;

pub struct Radio {
    http: Http,
    streams: Direct,
}

#[derive(Deserialize)]
struct Station {
    stationuuid: String,
    name: String,
    #[serde(default)]
    favicon: String,
    clickcount: Option<u64>,
}

#[derive(Deserialize)]
struct Address {
    ok: bool,
    #[serde(default)]
    url: String,
}

/// What to look for. `genre:`, `country:` and `language:` narrow a search;
/// underscores stand for spaces in their values.
#[derive(Debug, Default, PartialEq, Eq)]
struct Wanted {
    name: String,
    filters: Vec<(&'static str, String)>,
}

impl Wanted {
    fn parse(query: &str) -> Self {
        let mut wanted = Self::default();
        for word in query.split_whitespace() {
            let filter = word.split_once(':').filter(|(_, value)| !value.is_empty());
            let Some((key, value)) = filter.and_then(|(key, value)| {
                let key = match key.to_ascii_lowercase().as_str() {
                    "genre" | "tag" => "tag",
                    "country" if value.len() == 2 => "countrycode",
                    "country" => "country",
                    "language" | "lang" => "language",
                    _ => return None,
                };
                Some((key, value.replace('_', " ").to_lowercase()))
            }) else {
                if !wanted.name.is_empty() {
                    wanted.name.push(' ');
                }
                wanted.name.push_str(word);
                continue;
            };
            wanted.filters.push((key, value));
        }
        wanted
    }
}

impl Radio {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            streams: Direct::new(ctx),
        }
    }

    fn api(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .get(format!("{API}{path}"))
            .header(reqwest::header::USER_AGENT, AGENT)
    }

    async fn stations(
        &self,
        text: Option<(&str, &str)>,
        filters: &[(&'static str, String)],
        limit: usize,
    ) -> Result<Vec<Station>> {
        let request = self
            .api("/stations/search")
            .query(&[
                ("hidebroken", "true"),
                ("order", "clickcount"),
                ("reverse", "true"),
                ("limit", &limit.clamp(1, MAX_HITS).to_string()),
            ])
            .query(text.as_slice())
            .query(filters);
        self.http.json(ID, request).await
    }
}

fn is_station(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn parse_link(url: &Url) -> Option<Link> {
    if !matches!(
        url.host_str()?,
        "www.radio-browser.info" | "radio-browser.info"
    ) {
        return None;
    }
    let mut segments = url.path_segments()?;
    let (page, id) = (segments.next()?, segments.next()?);
    (page == "history" && is_station(id)).then(|| Link::new(EntityKind::Track, id))
}

fn track_from(station: Station) -> Option<TrackInfo> {
    let title = station.name.trim();
    if title.is_empty() || !is_station(&station.stationuuid) {
        return None;
    }
    let url = format!("{PAGE}{}", station.stationuuid);
    let mut track = TrackInfo::new(ID, station.stationuuid, url, title);
    track.live = true;
    track.popularity = station.clickcount;
    track.artwork = Some(station.favicon).filter(|url| url.starts_with("https://"));
    Some(track)
}

#[async_trait]
impl Provider for Radio {
    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            search: true,
            audio: true,
            ..Capabilities::default()
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        if request.kind != EntityKind::Track {
            return Err(Error::Unsupported(format!("{ID} collections")));
        }
        let wanted = Wanted::parse(&request.query);
        let (name, filters) = (wanted.name.as_str(), &wanted.filters);
        let by_name = (!name.is_empty()).then_some(("name", name));
        let mut found = self.stations(by_name, filters, request.limit).await?;
        // "lofi" is a genre as well as a part of names.
        if found.is_empty() && !name.is_empty() {
            let genre = name.to_lowercase();
            let by_genre = Some(("tag", genre.as_str()));
            found = self.stations(by_genre, filters, request.limit).await?;
        }
        let tracks = found.into_iter().filter_map(track_from);
        Ok(tracks.map(SearchHit::track).collect())
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        let missing = || Error::NotFound(format!("{ID}: no such station"));
        if !is_station(id) {
            return Err(missing());
        }
        let request = self.api(&format!("/stations/byuuid/{id}"));
        let found: Vec<Station> = self.http.json(ID, request).await?;
        found
            .into_iter()
            .next()
            .and_then(track_from)
            .ok_or_else(missing)
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        if !is_station(&track.id) {
            return Err(Error::NotFound(format!("{ID}: no such station")));
        }
        // This address also counts the listener, which ranks the directory.
        let request = self.api(&format!("/url/{}", track.id));
        let address: Address = self.http.json(ID, request).await?;
        if !address.ok {
            return Err(Error::NotFound(format!("{ID}: no such station")));
        }
        let mut source = self.streams.broadcast(&address.url).await?;
        source.provider = ID;
        Ok(source)
    }

    async fn health(&self) -> Result<()> {
        self.stations(None, &[], 1).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATION: &str = "4c5259b6-fd0d-48a7-977a-cae49695be66";

    #[test]
    fn a_query_is_a_name_and_filters() {
        let wanted = Wanted::parse("Groove  salad genre:Drum_and_Bass country:DE language:german");
        assert_eq!(wanted.name, "Groove salad");
        assert_eq!(
            wanted.filters,
            [
                ("tag", "drum and bass".to_owned()),
                ("countrycode", "de".to_owned()),
                ("language", "german".to_owned())
            ]
        );
        let named = Wanted::parse("country:vietnam mix:up genre:");
        assert_eq!(named.filters, [("country", "vietnam".to_owned())]);
        assert_eq!(named.name, "mix:up genre:");
    }

    #[test]
    fn a_station_is_live_and_has_a_page() {
        let station = |favicon: &str| {
            track_from(Station {
                stationuuid: STATION.into(),
                name: " Some Radio ".into(),
                favicon: favicon.into(),
                clickcount: Some(5),
            })
            .unwrap()
        };
        let track = station("https://example.com/a.png");
        assert!(track.live && track.artwork.is_some());
        assert_eq!(track.title, "Some Radio");
        let link = parse_link(&Url::parse(&track.url).unwrap()).unwrap();
        assert_eq!(link.id, STATION);
        assert_eq!(station("http://example.com/a.png").artwork, None);
        let other = Url::parse("https://www.radio-browser.info/history/../add").unwrap();
        assert_eq!(parse_link(&other), None);
        assert!(!is_station("4c5259b6-fd0d-48a7-977a-cae49695be6/"));
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use std::time::Duration;

    use super::*;
    use crate::types::Delivery;

    #[tokio::test]
    async fn live_search_and_play() {
        let p = Radio::new(&ProviderContext {
            http: Http::new(Duration::from_secs(25), 4, 8 << 20, false).unwrap(),
            config: std::sync::Arc::default(),
        });
        for query in ["groove salad", "genre:jazz country:FR", "language:japanese"] {
            let hits = p.search(&SearchRequest::tracks(query, 5)).await.unwrap();
            assert!(!hits.is_empty(), "{query}");
        }
        let hits = p.search(&SearchRequest::tracks("lofi", 10)).await.unwrap();
        let mut played = 0;
        for track in hits.into_iter().filter_map(SearchHit::into_track) {
            assert_eq!(p.track(&track.id).await.unwrap().id, track.id);
            match p.resolve_audio(&track).await {
                Ok(source) => {
                    assert!(!source.seekable && source.delivery != Delivery::Progressive);
                    played += 1;
                }
                Err(error) => println!("{}: {error}", track.title),
            }
        }
        assert!(played >= 5, "{played}");
        p.health().await.unwrap();
    }
}
