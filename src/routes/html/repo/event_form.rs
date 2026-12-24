//! The event forms: the add form, the edit row, and the draft both fill from.

use chrono_tz::Tz;
use maud::{Html, html};

use crate::routes::html::{field, field_compact, spinner};
use crate::types::Event;

/// Longest accepted `kind`. Kinds are chips and datalist entries — short labels
/// like "release" or "hn" — and the cap is what keeps a pasted paragraph from
/// becoming one. Here rather than beside the validator because both forms'
/// `maxlength` render it; `routes::events` checks against the same constant.
pub const KIND_MAX_CHARS: usize = 40;

/// A submission the handler refused, on its way back to the browser: the values
/// as typed, plus a message under each field that failed.
///
/// Its presence is also the add form's open/closed state — a form that bounced
/// has to be visible for its messages to mean anything.
#[derive(Debug, Default)]
pub struct EventDraft {
    pub date: String,
    pub title: String,
    pub notes: String,
    pub url: String,
    pub kind: String,
    pub errors: EventErrors,
}

/// One message per field, so a single round trip reports everything wrong with
/// a submission rather than the first thing wrong with it.
#[derive(Debug, Default)]
pub struct EventErrors {
    pub date: Option<String>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub kind: Option<String>,
}

impl EventErrors {
    pub fn any(&self) -> bool {
        self.date.is_some() || self.title.is_some() || self.url.is_some() || self.kind.is_some()
    }
}

/// A stored event as edit-form values: what the GET edit route hands to
/// [`event_form_row`], with nothing wrong yet.
impl From<&Event> for EventDraft {
    fn from(event: &Event) -> Self {
        EventDraft {
            date: event.date.clone(),
            title: event.title.clone(),
            notes: event.notes.clone(),
            url: event.url.clone().unwrap_or_default(),
            kind: event.kind.clone().unwrap_or_default(),
            errors: EventErrors::default(),
        }
    }
}

/// The calendar day `now` falls on in `tz`, as the `YYYY-MM-DD` an
/// `<input type="date">` expects.
///
/// Split out of the form so the zone arithmetic is testable against a fixed
/// instant; the caller supplies the clock. An event is something the user did
/// on a day they name, so the default is their day — the chart column it lands
/// on is still a UTC day key, which is what the label on that column says.
fn local_day(now: chrono::DateTime<chrono::Utc>, tz: Tz) -> String {
    now.with_timezone(&tz).format("%Y-%m-%d").to_string()
}

/// The "Add event" disclosure.
///
/// The htmx attributes sit on the `<form>`, not on the button: htmx serializes
/// a form's named fields on submit, so pressing Enter in a field works and no
/// `hx-include` has to enumerate them.
///
/// Only the submit button is disabled for the life of the request, not the
/// form: a second press before the swap arrives creates a second event, and
/// this is the one control on the page where that means a duplicate row rather
/// than a repeated read.
///
/// `novalidate`, with `required` and `type=url` kept for what they mean. The
/// browser's bubbles stopped an empty title on this form, while the edit row,
/// which is not a form, sent the same mistake to the server and got the styled
/// inline message back. One path now reports every mistake: the server's.
/// `method` and `action` are for a submission without JavaScript, which would
/// otherwise be a GET that drops the entry into the address bar. As a POST it
/// reaches the CSRF check and is refused with the styled page.
///
/// The `data-confirm-*` copy is for the one question adding can raise: app.js
/// asks before the swap throws away typing in a row being edited.
///
/// Each field sits in its own wrapper so the form can be a grid: Date, Title
/// and Kind on one line, Link and Notes full width. `field` emits label,
/// control and message as siblings, and the control and its `small` must stay
/// adjacent for Pico's error colouring.
pub(super) fn event_add_form(repo_id: i64, draft: Option<&EventDraft>, tz: Tz) -> Html {
    let blank = EventDraft::default();
    let values = draft.unwrap_or(&blank);
    let errors = &values.errors;
    let date = match draft {
        Some(draft) => draft.date.clone(),
        None => local_day(chrono::Utc::now(), tz),
    };
    let action = format!("/repos/{repo_id}/events");
    html! {
        details class="wp-add-event" open[draft.is_some()] {
            summary { span aria-hidden="true" { "+ " } "Add event" }
            form class="wp-event-form" method="post" action=(action) novalidate
                hx-post=(action)
                hx-target="#events-section"
                hx-swap="outerHTML"
                data-confirm-title="Unsaved changes"
                data-confirm-label="Add anyway"
                hx-disabled-elt="find button[type=submit]"
                hx-indicator="#event-add-spinner" {
                div class="wp-event-field" {
                    (field("event-date", "Date", errors.date.as_deref(), html! {
                        input type="date" id="event-date" name="date" value=(date) required
                            aria-invalid=[errors.date.is_some().then_some("true")]
                            aria-describedby=[errors.date.is_some().then_some("event-date-error")];
                    }))
                }
                div class="wp-event-field" {
                    (field("event-title", "Title", errors.title.as_deref(), html! {
                        input type="text" id="event-title" name="title" value=(values.title) required
                            aria-invalid=[errors.title.is_some().then_some("true")]
                            aria-describedby=[errors.title.is_some().then_some("event-title-error")];
                    }))
                }
                div class="wp-event-field" {
                    (field("event-kind", "Kind", errors.kind.as_deref(), html! {
                        input type="text" id="event-kind" name="kind" value=(values.kind)
                            maxlength=(KIND_MAX_CHARS)
                            list="kind-list" placeholder="release, hn, blog…"
                            aria-invalid=[errors.kind.is_some().then_some("true")]
                            aria-describedby=[errors.kind.is_some().then_some("event-kind-error")];
                    }))
                }
                // `type=url` is a browser-side nicety only; the scheme
                // allowlist that actually matters runs on the server.
                div class="wp-event-field wp-event-wide" {
                    (field("event-url", "Link", errors.url.as_deref(), html! {
                        input type="url" id="event-url" name="url" value=(values.url)
                            placeholder="https://…"
                            aria-invalid=[errors.url.is_some().then_some("true")]
                            aria-describedby=[errors.url.is_some().then_some("event-url-error")];
                    }))
                }
                // Notes cannot be rejected: anything is valid markdown.
                div class="wp-event-field wp-event-wide" {
                    (field("event-notes", "Notes", None, html! {
                        textarea id="event-notes" name="notes" rows="3"
                            placeholder="Markdown" { (values.notes) }
                    }))
                }
                div class="wp-actions wp-event-wide" {
                    button type="submit" id="event-add-submit" { "Add event" }
                    (spinner("event-add-spinner"))
                }
            }
        }
    }
}

/// The same row turned into inputs.
///
/// A `<tr>` cannot legally contain a `<form>`, so Save cannot rely on form
/// serialization the way the add form does — `hx-include="closest tr"` collects
/// the named inputs in this row instead. Save swaps the whole section (an
/// edited date reorders the table); Cancel swaps just this row back.
///
/// The values come in as an [`EventDraft`] rather than an [`Event`] because
/// this row is also the body of a rejected update: the handler re-renders it
/// with the submitted values and their messages (see `reject_update` in
/// `routes::events`), and a rejected submission has no `Event` to point at —
/// its whole problem is that it never became one.
///
/// Unlike [`event_row`](super::event_row) it carries no `data-kind`, so the kind filter cannot
/// hide it. The kind in it is the one being typed, and a rejected save under a
/// muted kind used to vanish with its error messages. Skipping the row by its
/// class in `applyFilter` was the rejected alternative: htmx keeps the old
/// row's `class` on the new one until settle, after the filter has run.
pub fn event_form_row(repo_id: i64, event_id: i64, values: &EventDraft) -> Html {
    let base = format!("/repos/{repo_id}/events/{event_id}");
    let errors = &values.errors;
    // Title, Link and Notes share the "Event" column, so their labels show:
    // nothing else on screen tells the three boxes apart. Date and Kind sit
    // under headers that say the same word, so theirs are hidden, until the
    // phone layout drops the headers and app.css shows them.
    let id = |name: &str| format!("ev-{event_id}-{name}");
    let (date, kind, title, url, notes) =
        (id("date"), id("kind"), id("title"), id("url"), id("notes"));
    html! {
        tr id=(format!("event-row-{event_id}")) class="wp-edit-row" {
            td {
                (field_compact(&date, "Date", errors.date.as_deref(), html! {
                    input type="date" id=(date) name="date" value=(values.date) required
                        aria-invalid=[errors.date.is_some().then_some("true")]
                        aria-describedby=[errors.date.is_some().then(|| format!("{date}-error"))];
                }))
            }
            td {
                (field_compact(&kind, "Kind", errors.kind.as_deref(), html! {
                    input type="text" id=(kind) name="kind" list="kind-list" value=(values.kind)
                        maxlength=(KIND_MAX_CHARS)
                        aria-invalid=[errors.kind.is_some().then_some("true")]
                        aria-describedby=[errors.kind.is_some().then(|| format!("{kind}-error"))];
                }))
            }
            td {
                (field(&title, "Title", errors.title.as_deref(), html! {
                    input type="text" id=(title) name="title" value=(values.title) required
                        aria-invalid=[errors.title.is_some().then_some("true")]
                        aria-describedby=[errors.title.is_some().then(|| format!("{title}-error"))];
                }))
                (field(&url, "Link", errors.url.as_deref(), html! {
                    input type="url" id=(url) name="url" placeholder="https://…" value=(values.url)
                        aria-invalid=[errors.url.is_some().then_some("true")]
                        aria-describedby=[errors.url.is_some().then(|| format!("{url}-error"))];
                }))
                (field(&notes, "Notes", None, html! {
                    textarea id=(notes) name="notes" rows="3" { (values.notes) }
                }))
            }
            td {
                // Each button disables only itself. `hx-disabled-elt="closest tr"`
                // would look tidier and would post an empty event: htmx drops
                // disabled inputs, and this row *is* what `hx-include` collects.
                // Save keeps Pico's fill: it is the one action on the row that
                // commits anything. Its `data-confirm-*` copy is for the
                // question app.js asks when the section swap would throw away
                // typing in another event form.
                button type="button" class="wp-action wp-action-primary"
                    id=(format!("event-save-{event_id}"))
                    data-save
                    hx-put=(base)
                    hx-include="closest tr"
                    hx-target="#events-section"
                    hx-swap="outerHTML"
                    data-confirm-title="Unsaved changes"
                    data-confirm-label="Save anyway"
                    hx-disabled-elt="this"
                    hx-indicator="closest tr" { "Save" }
                button type="button" class="wp-action" id=(format!("event-cancel-{event_id}"))
                    hx-get=(base)
                    hx-target="closest tr"
                    hx-swap="outerHTML"
                    hx-disabled-elt="this" { "Cancel" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::events_view;
    use super::super::{EventsView, events_section};
    use super::*;

    /// The bug this fixes: at 23:30 UTC a reader in Madrid is already on the
    /// next day, and the form used to pre-fill yesterday.
    #[test]
    fn local_day_uses_the_display_zone_not_utc() {
        let late = chrono::DateTime::parse_from_rfc3339("2026-08-17T23:30:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(local_day(late, Tz::UTC), "2026-08-17");
        assert_eq!(local_day(late, Tz::Europe__Madrid), "2026-08-18");
    }

    /// West of Greenwich the shift goes the other way.
    #[test]
    fn local_day_can_fall_behind_utc() {
        let early = chrono::DateTime::parse_from_rfc3339("2026-08-18T03:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(local_day(early, Tz::America__New_York), "2026-08-17");
    }

    /// The form must actually consult the zone, not just have one available.
    ///
    /// Kiritimati is +14 and Niue is -11 all year — 25 hours apart, so their
    /// calendar dates differ at every instant. A form that went back to
    /// `Utc::now()` would render the same date for both.
    #[test]
    fn the_add_form_pre_fills_the_day_in_the_display_zone() {
        let date_value = |markup: &str| {
            markup
                .split(r#"id="event-date" name="date" value=""#)
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .map(str::to_owned)
                .expect("the add form renders a date input with a value")
        };
        let east = event_add_form(1, None, Tz::Pacific__Kiritimati).into_string();
        let west = event_add_form(1, None, Tz::Pacific__Niue).into_string();
        assert_ne!(date_value(&east), date_value(&west));
    }

    /// One validation path: `novalidate` leaves every mistake to the server's
    /// inline messages, as on the edit row. `method` and `action` make a
    /// no-JS submit a POST, which CSRF refuses with a page, rather than a GET
    /// that drops the entry into the address bar.
    #[test]
    fn the_add_form_posts_without_javascript_and_leaves_validation_to_the_server() {
        let out = event_add_form(1, None, Tz::UTC).into_string();
        assert!(
            out.contains(concat!(
                r#"<form class="wp-event-form" method="post" action="/repos/1/events" novalidate "#,
                r#"hx-post="/repos/1/events""#
            )),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<summary><span aria-hidden="true">+ </span>Add event</summary>"#),
            "out was {out}"
        );
        assert!(out.contains(r#"maxlength="40""#), "out was {out}");
        // Both kind inputs carry the cap, so neither can be typed past it.
        let row = event_form_row(1, 7, &EventDraft::default()).into_string();
        assert!(row.contains(r#"maxlength="40""#), "row was {row}");
    }

    #[test]
    fn a_rejected_draft_reopens_the_form_with_its_values() {
        let draft = EventDraft {
            date: "nope".into(),
            title: "Kept".into(),
            notes: "kept notes".into(),
            url: "ftp://x".into(),
            kind: "release".into(),
            errors: EventErrors {
                date: Some("bad date".into()),
                url: Some("bad url".into()),
                ..EventErrors::default()
            },
        };
        let view = EventsView {
            draft: Some(&draft),
            ..events_view(&[], &[])
        };
        let out = events_section(&view).into_string();

        assert!(
            out.contains(r#"<details class="wp-add-event" open>"#),
            "out was {out}"
        );
        assert!(out.contains(r#"value="Kept""#), "out was {out}");
        assert!(out.contains(r#"value="ftp://x""#), "out was {out}");
        assert!(out.contains("kept notes"), "out was {out}");
        // One message per failed field, and none for the fields that passed.
        assert_eq!(
            out.matches(r#"class="wp-field-error" role="alert""#)
                .count(),
            2,
            "out was {out}"
        );
        assert!(out.contains("bad date"), "out was {out}");
        // A real label pointing at a real control, and the control pointing
        // back at its message: a `<small>` no input is described by is styling,
        // not an error a screenreader ever reads out.
        assert!(
            out.contains(r#"<label for="event-date">Date</label>"#),
            "out was {out}"
        );
        assert!(
            out.contains(
                r#"id="event-date" name="date" value="nope" required aria-invalid="true" aria-describedby="event-date-error""#
            ),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<small id="event-date-error" class="wp-field-error""#),
            "out was {out}"
        );
        // A field that passed is not dressed as invalid.
        assert!(
            out.contains(r#"<label for="event-title">Title</label>"#),
            "out was {out}"
        );
        assert_eq!(out.matches("aria-invalid").count(), 2, "out was {out}");
    }

    /// app.js may ask before an add or a save, because the section swap throws
    /// away typing in every other event form. Without this copy the dialog
    /// would read "Confirm / Confirm" and not say that OK still saves.
    #[test]
    fn adding_and_saving_carry_the_copy_for_the_unsaved_changes_question() {
        let add = event_add_form(1, None, Tz::UTC).into_string();
        assert!(
            add.contains(r#"data-confirm-title="Unsaved changes" data-confirm-label="Add anyway""#),
            "add was {add}"
        );
        let row = event_form_row(1, 7, &EventDraft::default()).into_string();
        assert!(
            row.contains(
                r#"data-confirm-title="Unsaved changes" data-confirm-label="Save anyway""#
            ),
            "row was {row}"
        );
        // The question itself is only app.js's to raise: an `hx-confirm` here
        // would ask on every save.
        assert!(!add.contains("hx-confirm"), "add was {add}");
        assert!(!row.contains("hx-confirm"), "row was {row}");
    }

    #[test]
    fn the_add_form_disables_its_own_submit_and_names_a_spinner() {
        // Double-clicking Add is the one way to create a duplicate event, and
        // the button is the only thing that may be disabled: disabling the form
        // would take its inputs out of the submission with it.
        let out = events_section(&events_view(&[], &[])).into_string();
        assert!(
            out.contains(r#"hx-disabled-elt="find button[type=submit]""#),
            "out was {out}"
        );
        assert!(
            out.contains(r##"hx-indicator="#event-add-spinner""##),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<span id="event-add-spinner" class="htmx-indicator wp-spinner""#),
            "out was {out}"
        );
    }

    #[test]
    fn edit_row_actions_disable_only_themselves() {
        let out = event_form_row(1, 7, &EventDraft::default()).into_string();
        assert_eq!(
            out.matches(r#"hx-disabled-elt="this""#).count(),
            2,
            "out was {out}"
        );
        // Save serializes the row with `hx-include`, and htmx drops disabled
        // inputs — disabling the row would post an empty event.
        assert!(
            !out.contains(r#"hx-disabled-elt="closest tr""#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"hx-indicator="closest tr""#),
            "out was {out}"
        );
    }

    #[test]
    fn a_rejected_edit_row_shows_messages_and_keeps_what_was_typed() {
        let draft = EventDraft {
            date: "nope".into(),
            title: "Kept title".into(),
            notes: "kept notes".into(),
            url: "javascript:alert(1)".into(),
            kind: "release".into(),
            errors: EventErrors {
                date: Some("bad date".into()),
                url: Some("bad url".into()),
                ..EventErrors::default()
            },
        };
        let out = event_form_row(1, 7, &draft).into_string();

        // Still the same addressable row, so the swap replaces it in place.
        assert!(out.starts_with(r#"<tr id="event-row-7""#), "out was {out}");
        assert!(out.contains(r#"value="Kept title""#), "out was {out}");
        assert!(out.contains("kept notes"), "out was {out}");
        // The bad values come back as typed — inert attribute text, never an
        // href — with one message per failed field and none for the rest.
        assert!(out.contains(r#"value="javascript:alert(1)""#), "{out}");
        assert!(!out.contains("href="), "out was {out}");
        assert_eq!(
            out.matches(r#"class="wp-field-error" role="alert""#)
                .count(),
            2,
            "out was {out}"
        );
        assert!(out.contains("bad date"), "out was {out}");
        assert!(out.contains("bad url"), "out was {out}");
        // Same wiring as the add form, at the row's own ids.
        assert!(
            out.contains(
                r#"id="ev-7-url" name="url" placeholder="https://…" value="javascript:alert(1)" aria-invalid="true" aria-describedby="ev-7-url-error""#
            ),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<small id="ev-7-url-error" class="wp-field-error""#),
            "out was {out}"
        );
        assert_eq!(out.matches("aria-invalid").count(), 2, "out was {out}");
    }

    /// Three boxes stacked in one "Event" column need their names on screen;
    /// Date and Kind have a column header each.
    #[test]
    fn the_edit_row_shows_the_labels_its_column_header_does_not() {
        let out = event_form_row(1, 7, &EventDraft::default()).into_string();
        for (name, label) in [("title", "Title"), ("url", "Link"), ("notes", "Notes")] {
            assert!(
                out.contains(&format!(r#"<label for="ev-7-{name}">{label}</label>"#)),
                "out was {out}"
            );
        }
        for (name, label) in [("date", "Date"), ("kind", "Kind")] {
            assert!(
                out.contains(&format!(
                    r#"<label for="ev-7-{name}" class="wp-visually-hidden">{label}</label>"#
                )),
                "out was {out}"
            );
        }
    }
}
