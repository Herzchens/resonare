"""Builds eval/recording_pairs.tsv: labeled (reference, candidate) pairs for
`matching::verify`, the check every fallback candidate must pass.

Labels come from an oracle, not from the code under test:
- same: a MusicBrainz recording that carries the reference's ISRC.
- different: a Deezer track with another ISRC that is plainly another
  recording: a version marker the reference lacks (live, remix, ...), or a
  performer who shares no name with the reference's.
Pairs the oracle cannot settle are left out.

The reference keeps its ISRC; the candidate has none, as a YouTube result has
none, so the verdict rests on title, artists and duration.

    python3 eval/build_recording_pairs.py eval/recording_pairs.tsv

Needs the network. Deezer and MusicBrainz are public and keyless; MusicBrainz
is asked at most once a second.
"""

import json
import re
import sys
import time
import unicodedata
import urllib.parse
import urllib.request

AGENT = {"User-Agent": "resonare-eval/0.1"}
VERSION = re.compile(
    r"\b(live|remix|mix|acoustic|instrumental|karaoke|sped up|slowed|cover|demo|"
    r"edit|version|unplugged|session|rework|bootleg|mashup|nightcore|8d)\b",
    re.I,
)
# A remaster is the same performance, not another recording.
REMASTER = re.compile(r"\bremaster(ed)?\b", re.I)
# Same-recording pairs further apart than this are left out (plan: <= 2 s).
SAME_TOLERANCE_MS = 2000
# Playlists searched on Deezer, and the category of their tracks.
SOURCES = [
    ("top worldwide", "normal"),
    ("top usa", "normal"),
    ("top uk", "normal"),
    ("top france", "normal"),
    ("top brasil", "normal"),
    ("top mexico", "normal"),
    ("top germany", "normal"),
    ("80s hits", "normal"),
    ("90s hits", "normal"),
    ("rock classics", "normal"),
    ("top japan", "language"),
    ("top south korea", "language"),
    ("top vietnam", "language"),
    ("top thailand", "language"),
    ("top taiwan", "language"),
    ("top indonesia", "language"),
]
PER_PLAYLIST = 40
_last_mb = 0.0


def get(url, musicbrainz=False):
    global _last_mb
    if musicbrainz:
        wait = 1.1 - (time.monotonic() - _last_mb)
        if wait > 0:
            time.sleep(wait)
        _last_mb = time.monotonic()
    for attempt in range(4):
        try:
            request = urllib.request.Request(url, headers=AGENT)
            with urllib.request.urlopen(request, timeout=20) as response:
                return json.load(response)
        except Exception:  # noqa: BLE001 - retried, then given up below
            time.sleep(2 * (attempt + 1))
    return None


def deezer(path, **query):
    url = f"https://api.deezer.com/{path}"
    if query:
        url += "?" + urllib.parse.urlencode(query)
    return get(url) or {}


def words(text):
    text = unicodedata.normalize("NFKC", text).casefold()
    return set(re.findall(r"\w+", text))


def non_latin(text):
    return any(unicodedata.name(c, "").split()[0] in
               ("CJK", "HIRAGANA", "KATAKANA", "HANGUL", "THAI", "ARABIC", "CYRILLIC",
                "DEVANAGARI", "HEBREW", "GREEK")
               for c in text)


def artists_of(track):
    names = [c["name"] for c in track.get("contributors") or []]
    return names or [track["artist"]["name"]]


def reference_tracks():
    seen = {}
    for query, category in SOURCES:
        found = deezer("search/playlist", q=query, limit=1).get("data") or []
        if not found:
            continue
        listing = deezer(f"playlist/{found[0]['id']}/tracks", limit=PER_PLAYLIST)
        for item in listing.get("data") or []:
            if item["id"] in seen:
                continue
            track = deezer(f"track/{item['id']}")
            if track.get("isrc") and track.get("duration"):
                seen[item["id"]] = (track, category)
    return list(seen.values())


def musicbrainz_same(track):
    """A MusicBrainz recording with the track's ISRC, as a candidate."""
    data = get(
        f"https://musicbrainz.org/ws/2/isrc/{track['isrc']}?inc=artist-credits&fmt=json",
        musicbrainz=True,
    )
    for recording in (data or {}).get("recordings") or []:
        if not recording.get("length") or not recording.get("title"):
            continue
        credit = [c["name"] for c in recording.get("artist-credit") or []]
        if credit:
            return recording["title"], credit, recording["length"]
    return None


def deezer_different(track):
    """A Deezer track that is certainly another recording, or None."""
    reference_title = track["title"]
    reference_artists = set().union(*(words(a) for a in artists_of(track)))
    candidates = []
    for query in (f'{track["artist"]["name"]} {reference_title} live',
                  f'{track["artist"]["name"]} {reference_title} remix',
                  reference_title):
        candidates += deezer("search/track", q=query, limit=10).get("data") or []
    for item in candidates:
        if item.get("isrc") == track["isrc"] or item["id"] == track["id"]:
            continue
        title = item["title"]
        marker = (VERSION.search(title) and not VERSION.search(reference_title)
                  and not REMASTER.search(title))
        same_name = words(title) >= words(re.sub(VERSION, "", reference_title))
        other_performer = not (words(item["artist"]["name"]) & reference_artists)
        if marker or (same_name and other_performer):
            detail = deezer(f"track/{item['id']}")
            if detail.get("isrc") and detail["isrc"] != track["isrc"] and detail.get("duration"):
                return detail["title"], artists_of(detail), detail["duration"] * 1000
    return None


def hard(reference, candidate_title, candidate_artists, candidate_ms):
    title_differs = words(reference["title"]) != words(candidate_title)
    artists_differ = {a.casefold() for a in artists_of(reference)} != {
        a.casefold() for a in candidate_artists}
    duration_differs = abs(reference["duration"] * 1000 - candidate_ms) > 2000
    return title_differs or artists_differ or duration_differs


def clean(text):
    return " ".join(str(text).split())


def main():
    out = sys.argv[1]
    rows = []
    for track, category in reference_tracks():
        language = category == "language" or non_latin(track["title"] + track["artist"]["name"])
        same = musicbrainz_same(track)
        if same and abs(track["duration"] * 1000 - same[2]) > SAME_TOLERANCE_MS:
            same = None
        if same:
            kind = "language" if language else (
                "hard" if hard(track, *same) else "normal")
            rows.append((kind, "same", track, *same, "musicbrainz-isrc"))
        different = deezer_different(track)
        if different:
            rows.append(("negative", "different", track, *different, "deezer-other-isrc"))
        print(f"{len(rows)} pairs", file=sys.stderr, flush=True)
    with open(out, "w", encoding="utf-8", newline="\n") as f:
        f.write("# category\texpected\tref_title\tref_artists\tref_ms\tref_isrc\t"
                "cand_title\tcand_artists\tcand_ms\tlabel_source\n")
        for kind, expected, ref, title, artists, ms, source in rows:
            f.write("\t".join([
                kind, expected, clean(ref["title"]), "; ".join(map(clean, artists_of(ref))),
                str(ref["duration"] * 1000), ref["isrc"], clean(title),
                "; ".join(map(clean, artists)), str(int(ms)), source,
            ]) + "\n")


if __name__ == "__main__":
    main()
