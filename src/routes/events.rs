//! Event timeline CRUD: the one part of watchpost the user writes to.
//!
//! Two things make this module load-bearing rather than routine.
//!
//! The first is [`validate`]. `event_row` renders a stored `url` straight into
//! an `<a href>` with no check at render time, so this is the only place a
//! `javascript:` link is ever stopped — and maud's escaping is no help there,
//! because such a value is a valid attribute string. What is stored is the
//! *serialization of the parsed URL*, not the submitted text, so the stored
//! value provably begins with the scheme that was allowlisted.
//!
//! The second is scoping. Every route names an event by two path segments, and
//! the id is the user's to choose; [`queries::event_by_id`] resolves it against
//! the repo in the path, so an event can never be read or written through a
//! repo that does not own it. That check and the write share one `db.call`
//! closure, which runs under the connection mutex, so nothing can slip between
//! them.
//!
//! Every mutation answers with the whole `#events-section` — see
//! [`events_section`] for why a single row would not do — except a rejected
//! update, which answers with its edit row re-rendered in place (see
//! [`reject_update`]) so the correction is resubmitted as a PUT rather than
//! landing in the add form and creating a duplicate.

use std::ops::RangeInclusive;
use std::sync::Arc;

use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{Datelike, NaiveDate};
use chrono_tz::Tz;
use maud::Html;
use rusqlite::Connection;
use serde::Deserialize;

use crate::db::queries;
use crate::errors::{AppError, DbError};
use crate::routes::PathId;
use crate::routes::html::repo::{
    EventDraft, EventErrors, EventsView, ImpactSeries, KIND_MAX_CHARS, event_form_row,
    event_impact, event_row, events_section, older_rows,
};
use crate::routes::repo::all_window;
use crate::state::AppState;
use crate::timeline;
use crate::types::{Event, EventSource, Metric, NewEvent};

/// The add and edit forms, which post the same field set.
///
/// Every field defaults, so a missing one is a validation message under the
/// right input rather than an extractor rejection with an empty body — htmx
/// would happily swap that empty body into the page.
#[derive(Debug, Default, Deserialize)]
pub struct EventForm {
    #[serde(default)]
    date: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    kind: String,
}

/// POST /repos/{id}/events
pub async fn event_create(
    State(state): State<Arc<AppState>>,
    PathId(repo_id): PathId<i64>,
    Form(form): Form<EventForm>,
) -> Result<Response, AppError> {
    let outcome = state
        .db
        .call(move |conn| {
            if !queries::repo_is_visible(conn, repo_id)? {
                return Ok(None);
            }
            let draft = match validate(repo_id, form) {
                Ok(new) => {
                    queries::insert_event(conn, &new)?;
                    None
                }
                Err(draft) => Some(draft),
            };
            Ok(Some((draft, section_data(conn, repo_id)?)))
        })
        .await?;

    let (draft, data) = outcome.ok_or(AppError::NotFound)?;
    let flash = draft.is_none().then_some("Event added.");
    Ok(respond(repo_id, &data, draft, flash, state.cfg.timezone))
}

/// PUT /repos/{id}/events/{eid}
///
/// htmx sends a PUT with a form-encoded body, which axum's `Form` reads for
/// every method but GET — the same extractor serves both this and the create.
pub async fn event_update(
    State(state): State<Arc<AppState>>,
    PathId((repo_id, event_id)): PathId<(i64, i64)>,
    Form(form): Form<EventForm>,
) -> Result<Response, AppError> {
    let outcome = state
        .db
        .call(move |conn| {
            if !owned(conn, repo_id, event_id)? {
                return Ok(None);
            }
            Ok(Some(match validate(repo_id, form) {
                Ok(new) => {
                    queries::update_event(conn, event_id, &new)?;
                    Ok(section_data(conn, repo_id)?)
                }
                Err(draft) => Err(draft),
            }))
        })
        .await?;

    match outcome.ok_or(AppError::NotFound)? {
        Ok(data) => Ok(respond(
            repo_id,
            &data,
            None,
            Some("Event saved."),
            state.cfg.timezone,
        )),
        Err(draft) => Ok(reject_update(repo_id, event_id, &draft)),
    }
}

/// DELETE /repos/{id}/events/{eid}
pub async fn event_delete(
    State(state): State<Arc<AppState>>,
    PathId((repo_id, event_id)): PathId<(i64, i64)>,
) -> Result<Response, AppError> {
    let data = state
        .db
        .call(move |conn| {
            if !owned(conn, repo_id, event_id)? {
                return Ok(None);
            }
            queries::delete_event(conn, event_id)?;
            Ok(Some(section_data(conn, repo_id)?))
        })
        .await?
        .ok_or(AppError::NotFound)?;

    Ok(respond(
        repo_id,
        &data,
        None,
        Some("Event deleted."),
        state.cfg.timezone,
    ))
}

/// GET /repos/{id}/events/{eid} — the display row, which is what the edit
/// form's Cancel button swaps back in.
///
/// Rendered from the same section data a mutation answers with, because a row
/// is not quite independent of the rest: whether it is one of the older rows
/// the page collapses depends on where it sorts. A row that came back without
/// knowing would reappear in a collapsed list.
pub async fn event_row_get(
    State(state): State<Arc<AppState>>,
    PathId((repo_id, event_id)): PathId<(i64, i64)>,
) -> Result<Html, AppError> {
    let data = state
        .db
        .call(move |conn| {
            if queries::event_by_id(conn, repo_id, event_id)?.is_none() {
                return Ok(None);
            }
            Ok(Some(section_data(conn, repo_id)?))
        })
        .await?
        .ok_or(AppError::NotFound)?;
    let index = data
        .events
        .iter()
        .position(|event| event.source == EventSource::Owner && event.id == event_id)
        .ok_or(AppError::NotFound)?;
    let event = &data.events[index];
    Ok(event_row(
        repo_id,
        event,
        older_rows(&data.events)[index],
        event_impact(data.impact(), event, &data.events).as_ref(),
    ))
}

/// GET /repos/{id}/events/{eid}/edit — the same row as inputs.
pub async fn event_edit_form(
    State(state): State<Arc<AppState>>,
    PathId((repo_id, event_id)): PathId<(i64, i64)>,
) -> Result<Html, AppError> {
    let event = fetch(&state, repo_id, event_id).await?;
    Ok(event_form_row(repo_id, event_id, &EventDraft::from(&event)))
}

// ---------------------------------------------------------------------------
// Shared pieces
// ---------------------------------------------------------------------------

/// What one `#events-section` render needs from the db.
struct SectionData {
    events: Vec<Event>,
    kinds: Vec<String>,
    /// Day keys and the two dense series the impact lines read, over the
    /// repo's whole history.
    labels: Vec<String>,
    views: Vec<Option<i64>>,
    stars: Vec<Option<i64>>,
}

impl SectionData {
    fn impact(&self) -> ImpactSeries<'_> {
        ImpactSeries {
            labels: &self.labels,
            views: &self.views,
            stars: &self.stars,
        }
    }
}

/// The section's data, impact series included. These come from the same
/// dense readers and the same [`all_window`] the page's chart payload does,
/// so a re-rendered row's impact line agrees with the one the page load drew.
/// Without them a mutation's swap would drop every impact line until the next
/// reload; over the bare history span, a young repo's star change would read
/// differently after a swap.
fn section_data(conn: &Connection, repo_id: i64) -> Result<SectionData, DbError> {
    let window = all_window(conn, repo_id)?;
    let stars = queries::dense_series(conn, repo_id, Metric::Stars, window)?;
    let views = queries::dense_series(conn, repo_id, Metric::ViewsCount, window)?;
    let events = queries::timeline(conn, repo_id)?;
    Ok(SectionData {
        kinds: timeline::kinds(&events),
        events,
        labels: stars.iter().map(|(date, _)| date.clone()).collect(),
        stars: stars.into_iter().map(|(_, value)| value).collect(),
        views: views.into_iter().map(|(_, value)| value).collect(),
    })
}

/// Whether this repo has a page and this event belongs to it. Both halves are
/// 404s, and neither is worth distinguishing to the caller.
fn owned(conn: &Connection, repo_id: i64, event_id: i64) -> Result<bool, DbError> {
    Ok(queries::repo_is_visible(conn, repo_id)?
        && queries::event_by_id(conn, repo_id, event_id)?.is_some())
}

async fn fetch(state: &AppState, repo_id: i64, event_id: i64) -> Result<Event, AppError> {
    state
        .db
        .call(move |conn| queries::event_by_id(conn, repo_id, event_id))
        .await?
        .ok_or(AppError::NotFound)
}

/// A mutation's response: the section, with the add form reopened when a
/// create was rejected, and `flash` as its one confirmation line otherwise.
///
/// 422 rather than 200 on a rejected submission. htmx's *default* config
/// discards a 4xx body, so this contract only works because
/// `assets/htmx-config.js` overrides `htmx.config.responseHandling` to swap
/// 422s. With that in place the reopened form with its messages lands where
/// the section was, while the status still says the request did not take
/// effect.
fn respond(
    repo_id: i64,
    data: &SectionData,
    draft: Option<Box<EventDraft>>,
    flash: Option<&str>,
    tz: Tz,
) -> Response {
    let markup = events_section(&EventsView {
        repo_id,
        events: &data.events,
        kinds: &data.kinds,
        draft: draft.as_deref(),
        flash,
        impact: Some(data.impact()),
        tz,
    });
    match draft {
        Some(_) => (StatusCode::UNPROCESSABLE_ENTITY, markup).into_response(),
        None => markup.into_response(),
    }
}

/// A rejected update: the edit row re-rendered in place, holding what was
/// typed plus a message under each refused field.
///
/// Routing this through the section instead (the create path) would put the
/// edit's values into the *add* form — whose submit is an `hx-post` create —
/// so a user who corrected the value and resubmitted would duplicate the event
/// rather than update it.
///
/// The Save button's request-side target is `#events-section` (the success
/// case reorders the table), so this response retargets itself: htmx applies
/// `HX-Retarget`/`HX-Reswap` from any response it swaps, and the
/// `responseHandling` override in `assets/htmx-config.js` is what makes it swap
/// a 422 at all.
fn reject_update(repo_id: i64, event_id: i64, draft: &EventDraft) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        [
            ("HX-Retarget", format!("#event-row-{event_id}")),
            ("HX-Reswap", "outerHTML".to_owned()),
        ],
        event_form_row(repo_id, event_id, draft),
    )
        .into_response()
}

/// The years an event may fall in.
///
/// Four digits is what the column's text order depends on: chrono also parses
/// `+20260-01-01` and `-0001-01-01`, and both sort before every real date. The
/// lower bound catches a two-digit year, which a date picker sends as `0026`
/// while it is being typed. A bound near GitHub's founding was rejected, since
/// a project's own history may be older than its repository.
const EVENT_YEARS: RangeInclusive<i32> = 1970..=9999;

/// Turn a submission into a row to write, or into the draft that re-renders the
/// form with everything wrong with it.
///
/// Every field is checked before returning, so one round trip reports every
/// problem instead of revealing them one refusal at a time.
///
/// The draft is boxed because it is much the larger of the two outcomes and by
/// far the rarer: keeping it off the stack costs one allocation on the path
/// that was already going to re-render a whole section.
fn validate(repo_id: i64, form: EventForm) -> Result<NewEvent, Box<EventDraft>> {
    let (date, title, url, kind) = (
        form.date.trim(),
        form.title.trim(),
        form.url.trim(),
        form.kind.trim(),
    );
    let mut errors = EventErrors::default();

    // Parsed, then re-formatted: `%Y-%m-%d` also accepts `2026-8-1`, and events
    // are ordered by a lexicographic compare on this column, so an unpadded
    // date would sort into the wrong place for good.
    let parsed_date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok();
    if date.is_empty() {
        // The only way to send an empty date is to clear the picker, which
        // shows the reader's own date format, not this one: name the missing
        // value rather than a format they never saw.
        errors.date = Some("Pick a date.".to_owned());
    } else {
        match parsed_date {
            None => errors.date = Some("Use a date in YYYY-MM-DD form.".to_owned()),
            Some(parsed) if !EVENT_YEARS.contains(&parsed.year()) => {
                errors.date = Some(format!(
                    "Use a year from {} to {}.",
                    EVENT_YEARS.start(),
                    EVENT_YEARS.end()
                ));
            }
            Some(_) => {}
        }
    }

    if title.is_empty() {
        errors.title = Some("A title is required.".to_owned());
    }

    // Empty means "no link", not "an empty link" — an empty href would render
    // as a live anchor pointing back at the page.
    let checked_url = if url.is_empty() {
        None
    } else {
        // The parsed URL's own serialization is stored, never the submitted
        // text: it is guaranteed to begin with the scheme that was just
        // allowlisted, which the raw string only appears to.
        match crate::urlcheck::validate_event_url(url) {
            Ok(parsed) => Some(parsed.to_string()),
            Err(_) => {
                errors.url = Some("Links must start with http:// or https://.".to_owned());
                None
            }
        }
    };

    let checked_kind = if kind.is_empty() {
        None
    } else if kind.chars().count() > KIND_MAX_CHARS {
        errors.kind = Some(format!(
            "Keep the kind to {KIND_MAX_CHARS} characters or fewer."
        ));
        None
    } else {
        Some(kind.to_owned())
    };

    if errors.any() {
        return Err(Box::new(EventDraft {
            date: form.date,
            title: form.title,
            notes: form.notes,
            url: form.url,
            kind: form.kind,
            errors,
        }));
    }

    Ok(NewEvent {
        repo_id,
        date: parsed_date
            .expect("a missing date is an error above")
            .format("%Y-%m-%d")
            .to_string(),
        title: title.to_owned(),
        // Notes are markdown, rendered through `render_markdown` — untrimmed
        // because leading whitespace is significant there.
        notes: form.notes,
        url: checked_url,
        kind: checked_kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(date: &str, title: &str, url: &str, kind: &str) -> EventForm {
        EventForm {
            date: date.to_owned(),
            title: title.to_owned(),
            notes: String::new(),
            url: url.to_owned(),
            kind: kind.to_owned(),
        }
    }

    #[test]
    fn a_valid_submission_is_trimmed_and_normalised() {
        let new = validate(
            3,
            form(" 2026-8-1 ", "  Launch  ", " https://example.com ", " hn "),
        )
        .expect("should validate");

        assert_eq!(new.repo_id, 3);
        assert_eq!(new.date, "2026-08-01");
        assert_eq!(new.title, "Launch");
        assert_eq!(new.kind.as_deref(), Some("hn"));
        // The url crate's serialization, not the submitted text.
        assert_eq!(new.url.as_deref(), Some("https://example.com/"));
    }

    #[test]
    fn blank_optional_fields_become_none() {
        let new = validate(1, form("2026-08-01", "x", "   ", "  ")).expect("should validate");
        assert_eq!(new.url, None);
        assert_eq!(new.kind, None);
    }

    #[test]
    fn every_bad_field_is_reported_together() {
        let draft = validate(
            1,
            form("nope", "  ", "javascript:alert(1)", &"k".repeat(41)),
        )
        .expect_err("should be rejected");

        assert!(draft.errors.date.is_some());
        assert!(draft.errors.title.is_some());
        assert!(draft.errors.url.is_some());
        assert!(draft.errors.kind.is_some());
        // Echoed back exactly as typed, so nothing is lost on the bounce.
        assert_eq!(draft.date, "nope");
        assert_eq!(draft.url, "javascript:alert(1)");
    }

    #[test]
    fn the_kind_cap_is_counted_in_characters_not_bytes() {
        // Forty multi-byte characters is a legal kind; forty-one is not.
        let ok = "☃".repeat(KIND_MAX_CHARS);
        assert_eq!(
            validate(1, form("2026-08-01", "x", "", &ok))
                .expect("at the cap")
                .kind,
            Some(ok)
        );
        assert!(validate(1, form("2026-08-01", "x", "", &"☃".repeat(41))).is_err());
    }

    #[test]
    fn only_http_schemes_reach_the_row() {
        for hostile in [
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,<script>",
            "file:///etc/passwd",
            "not a url",
        ] {
            let draft = validate(1, form("2026-08-01", "x", hostile, ""))
                .expect_err("{hostile:?} was accepted");
            assert!(draft.errors.url.is_some(), "{hostile:?} named no url error");
        }
    }

    /// The only way to send an empty date is to clear the picker, which shows
    /// the reader's own date format rather than ours, so the message names
    /// what is missing. A non-empty value that does not parse keeps the hint.
    #[test]
    fn an_empty_date_asks_for_one_and_a_bad_one_names_the_format() {
        let empty = validate(1, form("  ", "x", "", "")).expect_err("empty date");
        assert_eq!(empty.errors.date.as_deref(), Some("Pick a date."));
        let bad = validate(1, form("10/08/2026", "x", "", "")).expect_err("bad date");
        assert_eq!(
            bad.errors.date.as_deref(),
            Some("Use a date in YYYY-MM-DD form.")
        );
    }

    #[test]
    fn a_year_outside_1970_to_9999_is_refused_by_name() {
        for bad in ["0026-08-01", "1969-12-31", "-0001-01-01", "+20260-01-01"] {
            let Err(draft) = validate(1, form(bad, "x", "", "")) else {
                panic!("{bad:?} was accepted");
            };
            assert_eq!(
                draft.errors.date.as_deref(),
                Some("Use a year from 1970 to 9999."),
                "{bad:?}"
            );
        }
        for ok in ["1970-01-01", "9999-12-31"] {
            assert_eq!(validate(1, form(ok, "x", "", "")).unwrap().date, ok);
        }
    }

    /// "Under 40" was wrong: exactly forty is accepted.
    #[test]
    fn the_kind_message_matches_the_cap_it_enforces() {
        let draft = validate(
            1,
            form("2026-08-01", "x", "", &"k".repeat(KIND_MAX_CHARS + 1)),
        )
        .expect_err("over the cap");
        assert_eq!(
            draft.errors.kind.as_deref(),
            Some("Keep the kind to 40 characters or fewer.")
        );
    }
}
