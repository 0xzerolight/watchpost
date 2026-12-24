//! The repo timeline: the user's events and the repo's GitHub releases as one
//! list, for the events table and the chart markers.
//!
//! Releases are worked out here on every read rather than copied into
//! `events`. A copy would be a row the user can edit until it no longer says
//! what GitHub says, and one that outlives a release deleted there.

use std::collections::BTreeSet;

use chrono::NaiveDate;

use crate::types::{Event, EventSource, Release};

/// The kind a release carries: the one the add form suggests, so its filter
/// chip covers typed and automatic releases alike.
const RELEASE: &str = "release";

/// The kind of a release GitHub marks as a pre-release. Its own kind, so a
/// repo that publishes nightly builds can mute those and keep its releases.
/// Leaving pre-releases out was rejected: a public beta is announced and
/// downloaded like any other release, and a marker is what explains the spike.
const PRE_RELEASE: &str = "pre-release";

/// Both lists as one, newest day first. On a shared day the user's own events
/// come before the releases. Each input has to be newest first already.
///
/// A release the user already logged is left out (see [`logs`]).
pub fn merge(repo_id: i64, events: Vec<Event>, releases: &[Release]) -> Vec<Event> {
    let automatic: Vec<Event> = releases
        .iter()
        .filter(|release| !events.iter().any(|event| logs(event, release)))
        .map(|release| entry(repo_id, release))
        .collect();
    let mut all = events;
    all.extend(automatic);
    // Stable, so each day keeps the order described above.
    all.sort_by(|a, b| b.date.cmp(&a.date));
    all
}

/// The distinct kinds in `events`, sorted: one filter chip each.
pub fn kinds(events: &[Event]) -> Vec<String> {
    let kinds: BTreeSet<&str> = events.iter().filter_map(|e| e.kind.as_deref()).collect();
    kinds.into_iter().map(str::to_owned).collect()
}

fn entry(repo_id: i64, release: &Release) -> Event {
    let kind = if release.prerelease {
        PRE_RELEASE
    } else {
        RELEASE
    };
    Event {
        id: release.id,
        repo_id,
        date: release.date.clone(),
        title: title(release),
        notes: String::new(),
        url: release.url.clone(),
        kind: Some(kind.to_owned()),
        created_at: release.date.clone(),
        updated_at: release.date.clone(),
        source: EventSource::GitHub,
    }
}

/// The release's name, led by its tag unless the name already says it.
fn title(release: &Release) -> String {
    match release.name.as_deref().map(str::trim) {
        None | Some("") => release.tag.clone(),
        Some(name) if names_tag(name, &release.tag) => name.to_owned(),
        Some(name) => format!("{}: {name}", release.tag),
    }
}

/// Whether the user's `event` is this release, logged by hand: a release event
/// that links to it, whatever its day, or names the tag within a day of it.
///
/// The link is exact, so the day adds nothing to it. For a tag, the day either
/// side counts because the two dates come off different clocks:
/// a release carries its UTC day, and the add form offers the reader's own. An
/// evening release in the Americas was logged a day early and listed twice.
///
/// The tag has to match because a repo can publish twice in two days. The kind
/// has to match because a post that mentions the version, just as it came
/// out, is a second thing that happened.
fn logs(event: &Event, release: &Release) -> bool {
    let is_release = event.kind.as_deref().is_some_and(|kind| {
        kind.eq_ignore_ascii_case(RELEASE) || kind.eq_ignore_ascii_case(PRE_RELEASE)
    });
    is_release
        && ((event.url.is_some() && event.url == release.url)
            || (within_a_day(&event.date, &release.date) && names_tag(&event.title, &release.tag)))
}

fn within_a_day(a: &str, b: &str) -> bool {
    match (a.parse::<NaiveDate>(), b.parse::<NaiveDate>()) {
        (Ok(a), Ok(b)) => (a - b).num_days().abs() <= 1,
        _ => false,
    }
}

/// Whether one of the words of `text` is `tag`, give or take a leading `v`,
/// the letter case and punctuation around the word. Whole words, because
/// `v1.2` is not named by "v1.2.1".
fn names_tag(text: &str, tag: &str) -> bool {
    let tag = version(tag);
    !tag.is_empty() && text.split_whitespace().any(|word| version(word) == tag)
}

fn version(word: &str) -> String {
    let word = word
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    match word.strip_prefix('v') {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest.to_owned(),
        _ => word,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: i64, date: &str, title: &str, kind: Option<&str>) -> Event {
        Event {
            id,
            repo_id: 1,
            date: date.into(),
            title: title.into(),
            notes: String::new(),
            url: None,
            kind: kind.map(str::to_owned),
            created_at: "2026-08-01T00:00:00Z".into(),
            updated_at: "2026-08-01T00:00:00Z".into(),
            source: EventSource::Owner,
        }
    }

    fn release(id: i64, date: &str, tag: &str) -> Release {
        Release {
            id,
            tag: tag.into(),
            name: None,
            url: Some(format!("https://github.com/o/r/releases/tag/{tag}")),
            date: date.into(),
            prerelease: false,
        }
    }

    fn titles(events: &[Event]) -> Vec<&str> {
        events.iter().map(|e| e.title.as_str()).collect()
    }

    #[test]
    fn both_lists_become_one_newest_day_first() {
        let merged = merge(
            1,
            vec![
                event(2, "2026-08-05", "post", Some("reddit")),
                event(1, "2026-08-01", "launch", None),
            ],
            &[
                release(12, "2026-08-09", "v3"),
                release(11, "2026-08-05", "v2"),
                release(10, "2026-08-03", "v1"),
            ],
        );
        assert_eq!(titles(&merged), ["v3", "post", "v2", "v1", "launch"]);
        assert_eq!(merged[0].source, EventSource::GitHub);
        assert_eq!(merged[1].source, EventSource::Owner);
        assert_eq!(kinds(&merged), ["reddit", "release"]);
    }

    #[test]
    fn a_release_already_logged_by_hand_is_not_listed_twice() {
        let shipped = [release(10, "2026-08-03", "v1.2.0")];
        for title in [
            "v1.2.0",
            "V1.2.0",
            "Released 1.2.0!",
            "App (v1.2.0): faster",
        ] {
            let typed = event(1, "2026-08-03", title, Some("Release"));
            assert_eq!(titles(&merge(1, vec![typed], &shipped)), [title]);
        }
        for date in ["2026-08-03", "2026-08-20"] {
            let mut linked = event(1, date, "The big one", Some("pre-release"));
            linked.url = shipped[0].url.clone();
            assert_eq!(titles(&merge(1, vec![linked], &shipped)), ["The big one"]);
        }
    }

    #[test]
    fn only_the_same_release_within_a_day_counts_as_logged() {
        let shipped = [release(10, "2026-08-01", "v1.2")];
        // The reader's own day can be either side of the UTC one.
        for date in ["2026-07-31", "2026-08-01", "2026-08-02"] {
            let typed = event(1, date, "v1.2", Some("release"));
            assert_eq!(merge(1, vec![typed], &shipped).len(), 1, "{date}");
        }
        for (date, title, kind) in [
            // Another release, the same day or the next.
            ("2026-08-01", "v1.2.1", Some("release")),
            ("2026-08-01", "v1.2-rc1", Some("release")),
            ("2026-08-01", "Big news", Some("release")),
            ("2026-08-02", "v1.2.1", Some("release")),
            // A post about the release is its own event.
            ("2026-08-01", "Show HN: v1.2", Some("hn")),
            ("2026-08-01", "v1.2", None),
            ("2026-07-30", "v1.2", Some("release")),
            ("2026-08-03", "v1.2", Some("release")),
        ] {
            let merged = merge(1, vec![event(1, date, title, kind)], &shipped);
            assert_eq!(merged.len(), 2, "{title:?} on {date} hid the release");
        }
        // Nor is a post that links to it.
        let mut post = event(1, "2026-08-01", "Big news", Some("reddit"));
        post.url = shipped[0].url.clone();
        assert_eq!(merge(1, vec![post], &shipped).len(), 2);
    }

    #[test]
    fn a_release_is_titled_by_its_tag_and_name_without_repeating_either() {
        let mut r = release(1, "2026-08-03", "v2.0.0");
        for (name, expected) in [
            (None, "v2.0.0"),
            (Some("  "), "v2.0.0"),
            (Some("v2.0.0"), "v2.0.0"),
            (Some("App 2.0.0"), "App 2.0.0"),
            (Some("Big rewrite"), "v2.0.0: Big rewrite"),
        ] {
            r.name = name.map(str::to_owned);
            assert_eq!(title(&r), expected);
        }
    }

    #[test]
    fn a_pre_release_has_a_kind_of_its_own_to_mute() {
        let mut beta = release(1, "2026-08-03", "v2.0.0-beta.1");
        beta.prerelease = true;
        let merged = merge(1, vec![], &[beta, release(2, "2026-08-01", "v1")]);
        assert_eq!(kinds(&merged), ["pre-release", "release"]);
    }
}
