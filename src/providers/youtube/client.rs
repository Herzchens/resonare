//! InnerTube client profiles, session data and requests.

use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderValue, ORIGIN, USER_AGENT};
use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde_json::{Map, Number, Value, json};
use sha1::{Digest, Sha1};

use crate::error::{Error, Result};
use crate::net::Http;
use crate::types::ProviderId;

/// Desktop browser identity for page assets and web clients.
pub(super) const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// One InnerTube client identity. Values follow yt-dlp (Unlicense).
#[derive(Debug)]
pub(super) struct Profile {
    pub name: &'static str,
    client_name: &'static str,
    version: &'static str,
    client_id: &'static str,
    pub user_agent: &'static str,
    extra: &'static [(&'static str, &'static str)],
    android_sdk: Option<u32>,
    pub(super) host: &'static str,
    /// Stream URLs carry signature or `n` challenges.
    pub needs_player: bool,
    /// A signed-in cookie is accepted.
    pub cookies: bool,
}

/// Direct stream URLs without any JavaScript challenge.
pub(super) const VISIONOS: Profile = Profile {
    name: "visionos",
    client_name: "VISIONOS",
    version: "1.02",
    client_id: "101",
    user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 \
                 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
    extra: &[
        ("deviceMake", "Apple"),
        ("deviceModel", "RealityDevice17,1"),
        ("osName", "visionOS"),
        ("osVersion", "26.5.23O471"),
    ],
    android_sdk: None,
    host: "www.youtube.com",
    needs_player: false,
    cookies: false,
};

/// Covers "made for kids" items; needs the player script.
pub(super) const TV: Profile = Profile {
    name: "tv",
    client_name: "TVHTML5",
    version: "5.20260707",
    client_id: "7",
    user_agent: "Mozilla/5.0 (SMART-TV; Linux; Tizen 2.4.0) AppleWebKit/538.1 \
                 (KHTML, like Gecko) Version/2.4.0 TV Safari/538.1",
    extra: &[
        ("deviceMake", "Samsung"),
        ("deviceModel", "UKS9800"),
        ("osName", "Tizen"),
        ("osVersion", "2.4.0"),
    ],
    android_sdk: None,
    host: "www.youtube.com",
    needs_player: true,
    cookies: true,
};

/// Last resort. Its URLs are increasingly rejected without a PO token, which
/// the delivery probe detects.
pub(super) const ANDROID_VR: Profile = Profile {
    name: "android_vr",
    client_name: "ANDROID_VR",
    version: "1.65.10",
    client_id: "28",
    user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 \
                 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
    extra: &[
        ("deviceMake", "Oculus"),
        ("deviceModel", "Quest 3"),
        ("osName", "Android"),
        ("osVersion", "12L"),
    ],
    android_sdk: Some(32),
    host: "www.youtube.com",
    needs_player: false,
    cookies: false,
};

pub(super) const WEB: Profile = Profile {
    name: "web",
    client_name: "WEB",
    version: "2.20260708.00.00",
    client_id: "1",
    user_agent: BROWSER_USER_AGENT,
    extra: &[],
    android_sdk: None,
    host: "www.youtube.com",
    needs_player: false,
    cookies: true,
};

pub(super) const MUSIC: Profile = Profile {
    name: "web_music",
    client_name: "WEB_REMIX",
    version: "1.20260707.12.00",
    client_id: "67",
    user_agent: BROWSER_USER_AGENT,
    extra: &[],
    android_sdk: None,
    host: "music.youtube.com",
    needs_player: false,
    cookies: true,
};

/// Credentials derived from a browser cookie. Never logged.
#[derive(Clone)]
pub(super) struct Cookie {
    header: String,
    sapisid: Option<String>,
}

impl std::fmt::Debug for Cookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cookie(<redacted>)")
    }
}

impl Cookie {
    pub fn parse(raw: &str) -> Option<Self> {
        let header = raw.trim().trim_end_matches(';').to_owned();
        if header.is_empty() || HeaderValue::from_str(&header).is_err() {
            return None;
        }
        let value = |name: &str| {
            header.split(';').find_map(|pair| {
                let (key, value) = pair.trim().split_once('=')?;
                (key == name && !value.is_empty()).then(|| value.to_owned())
            })
        };
        let sapisid = value("__Secure-3PAPISID").or_else(|| value("SAPISID"));
        Some(Self { header, sapisid })
    }

    /// The `SAPISIDHASH` authorisation signed-in web requests carry.
    fn authorization(&self, origin: &str, timestamp: u64) -> Option<String> {
        let sapisid = self.sapisid.as_ref()?;
        let digest = Sha1::digest(format!("{timestamp} {sapisid} {origin}").as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Some(format!("SAPISIDHASH {timestamp}_{hex}"))
    }
}

/// One InnerTube request.
#[derive(Debug)]
pub(super) struct Call<'a> {
    pub provider: ProviderId,
    pub profile: &'a Profile,
    pub endpoint: &'a str,
    /// Request body without the `context` object.
    pub body: Value,
    pub region: &'a str,
    pub visitor: Option<&'a str>,
    pub cookie: Option<&'a Cookie>,
}

fn sensitive(value: &str) -> Option<HeaderValue> {
    let mut header = HeaderValue::from_str(value).ok()?;
    header.set_sensitive(true);
    Some(header)
}

fn context(profile: &Profile, region: &str, visitor: Option<&str>) -> Value {
    let mut client = Map::new();
    client.insert("clientName".into(), json!(profile.client_name));
    client.insert("clientVersion".into(), json!(profile.version));
    // Counts, durations and labels are parsed in their English form.
    client.insert("hl".into(), json!("en"));
    client.insert("gl".into(), json!(region));
    if !matches!(profile.client_name, "WEB" | "WEB_REMIX") {
        client.insert("userAgent".into(), json!(profile.user_agent));
    }
    for (key, value) in profile.extra {
        client.insert((*key).into(), json!(value));
    }
    if let Some(sdk) = profile.android_sdk {
        client.insert("androidSdkVersion".into(), json!(sdk));
    }
    if let Some(visitor) = visitor {
        client.insert("visitorData".into(), json!(visitor));
    }
    json!({ "client": client })
}

/// Members that describe buttons, menus, colours and tracking. They are most of
/// a reply, and nothing here reads them.
const UNREAD: [&str; 22] = [
    "accessibility",
    "accessibilityData",
    "clickTrackingParams",
    "commandMetadata",
    "endScreen",
    "engagementPanels",
    "expandableMetadata",
    "frameworkUpdates",
    "inlinePlaybackEndpoint",
    "loggingContext",
    "loggingDirectives",
    "menu",
    "menuButton",
    "modalEndpoint",
    "queueAddEndpoint",
    "serviceTrackingParams",
    "signalServiceEndpoint",
    "themedPalette",
    "thumbnailHoverOverlayToggleActionsViewModel",
    "thumbnailOverlayToggleButtonRenderer",
    "topLevelButtons",
    "trackingParams",
];

/// A reply without its [`UNREAD`] members, which are passed over while reading.
/// The page of a search is 4 MB of text and three times that as a tree.
struct Reply(Value);

impl<'de> Deserialize<'de> for Reply {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Tree.deserialize(deserializer).map(Self)
    }
}

/// Builds a [`Value`] as its own implementation does, less what is unread.
struct Tree;

impl<'de> DeserializeSeed<'de> for Tree {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Tree {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_unit<E>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> std::result::Result<Value, E> {
        Ok(Number::from_f64(value).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> std::result::Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> std::result::Result<Value, A::Error> {
        let mut list = Vec::new();
        while let Some(item) = items.next_element_seed(Self)? {
            list.push(item);
        }
        Ok(Value::Array(list))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> std::result::Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = members.next_key_seed(Member)? {
            match key {
                Some(key) => {
                    object.insert(key, members.next_value_seed(Self)?);
                }
                None => {
                    members.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Value::Object(object))
    }
}

/// The name of a member, or nothing for one that is unread.
struct Member;

impl<'de> DeserializeSeed<'de> for Member {
    type Value = Option<String>;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for Member {
    type Value = Option<String>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the name of a member")
    }

    fn visit_str<E>(self, name: &str) -> std::result::Result<Self::Value, E> {
        Ok((!UNREAD.contains(&name)).then(|| name.to_owned()))
    }
}

pub(super) async fn call(http: &Http, call: Call<'_>) -> Result<Value> {
    let Call {
        provider,
        profile,
        endpoint,
        mut body,
        region,
        visitor,
        cookie,
    } = call;
    if let Some(object) = body.as_object_mut() {
        object.insert("context".into(), context(profile, region, visitor));
    }
    let origin = format!("https://{}", profile.host);
    let url = format!("{origin}/youtubei/v1/{endpoint}?prettyPrint=false");
    let mut request = http
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .header(USER_AGENT, profile.user_agent)
        .header(ORIGIN, &origin)
        .header("X-Youtube-Client-Name", profile.client_id)
        .header("X-Youtube-Client-Version", profile.version)
        .body(body.to_string());
    if let Some(visitor) = visitor {
        request = request.header("X-Goog-Visitor-Id", visitor);
    }
    if let Some(cookie) = cookie.filter(|_| profile.cookies) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if let Some(header) = sensitive(&cookie.header) {
            request = request.header(COOKIE, header);
        }
        if let Some(header) = cookie
            .authorization(&origin, now)
            .and_then(|a| sensitive(&a))
        {
            request = request
                .header(AUTHORIZATION, header)
                .header("X-Origin", &origin)
                .header("X-Goog-AuthUser", "0");
        }
    }
    let Reply(value) = http.json(provider, request).await?;
    if let Some(error) = value.get("error") {
        let status = error
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(Error::unavailable(
            provider,
            format!("{endpoint} rejected by InnerTube ({status})"),
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_is_redacted_and_signed() {
        let cookie = Cookie::parse("a=1; SAPISID=secretvalue; b=2;").unwrap();
        assert!(!format!("{cookie:?}").contains("secretvalue"));
        let auth = cookie
            .authorization("https://www.youtube.com", 1_700_000_000)
            .unwrap();
        assert!(auth.starts_with("SAPISIDHASH 1700000000_"));
        assert_eq!(auth.len(), "SAPISIDHASH 1700000000_".len() + 40);
        assert!(!auth.contains("secretvalue"));
    }

    #[test]
    fn a_reply_is_read_without_its_menus_and_tracking() {
        let text = r#"{"menu": {"items": [1, {"a": [null]}]}, "trackingParams": "CAA=",
            "contents": [{"videoId": "a\u00e9\"", "menu": 5, "n": [-1, 2, 1.5, true, null, {}]}]}"#;
        let Reply(value) = serde_json::from_str(text).unwrap();
        assert_eq!(
            value,
            json!({"contents": [{"videoId": "a\u{e9}\"", "n": [-1, 2, 1.5, true, null, {}]}]})
        );
        let text = r#"{"responseContext": {"visitorData": "v", "serviceTrackingParams": []}}"#;
        let Reply(visitor) = serde_json::from_str(text).unwrap();
        assert_eq!(visitor, json!({"responseContext": {"visitorData": "v"}}));
        assert!(serde_json::from_str::<Reply>(r#"{"menu": [1, 2}"#).is_err());
        assert!(serde_json::from_str::<Reply>(r#"{"menu": 1} x"#).is_err());
    }

    #[test]
    fn invalid_cookies_are_ignored() {
        assert!(Cookie::parse("  ").is_none());
        assert!(Cookie::parse("a=1\r\nHost: evil").is_none());
        let plain = Cookie::parse("PREF=x").unwrap();
        assert!(plain.authorization("https://www.youtube.com", 1).is_none());
    }

    #[test]
    fn context_carries_device_fields_and_visitor() {
        let value = context(&ANDROID_VR, "VN", Some("visitor"));
        let client = &value["client"];
        assert_eq!(client["clientName"], "ANDROID_VR");
        assert_eq!(client["androidSdkVersion"], 32);
        assert_eq!(client["gl"], "VN");
        assert_eq!(client["visitorData"], "visitor");
        assert!(
            context(&WEB, "US", None)["client"]
                .get("userAgent")
                .is_none()
        );
    }
}
