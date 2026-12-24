//! The Events section: the filter chips, the timeline table and its rows.

use chrono_tz::Tz;
use maud::{Html, html};

use super::event_form::event_add_form;
use super::impact::impact_line;
use super::{
    EventDraft, EventImpact, EventMarker, ImpactSeries, SHOWN_ROWS, event_impact, more_toggle,
};
use crate::routes::html::{
    Notice, announced, empty_state, json_script, kind_class, plural, render_markdown, table_wrap,
};
use crate::types::{Event, EventSource};

// ---------------------------------------------------------------------------
// The event timeline
// ---------------------------------------------------------------------------

/// Everything one render of `#events-section` needs.
pub struct EventsView<'a> {
    pub repo_id: i64,
    /// Already ordered date-descending by the query.
    pub events: &'a [Event],
    /// Distinct kinds on this repo, for the filter chips and the datalist.
    pub kinds: &'a [String],
    pub draft: Option<&'a EventDraft>,
    /// One success line for the mutation this render answers ("Event
    /// added."). `None` on the page itself and on a rejected create.
    pub flash: Option<&'a str>,
    /// The series the rows' impact lines read. `None` renders no impact
    /// lines; the unit tests' bare views use that.
    pub impact: Option<ImpactSeries<'a>>,
    /// Display zone for the new-event date default.
    pub tz: Tz,
}

/// The whole timeline: what every successful mutation (and a rejected create)
/// answers with. The one exception is a rejected update, which re-renders its
/// edit row in place instead — see `reject_update` in `routes::events`.
///
/// Every mutation re-renders all of it rather than the row it touched, because
/// a row is not independent of the rest: an edited date reorders the table, a
/// new or removed kind adds or drops a filter chip and a datalist entry, and
/// the `#events-data` island the chart markers read has to agree with all of
/// them. One swap keeps them in step; several coordinated ones would not.
///
/// The flash is the confirmation. Before it, a successful add collapsed the
/// form and nothing else changed, and on a long list an event dated in the
/// past sorted out of sight, so a reader could not tell it had saved. It is a
/// line inside the section, so the next mutation replaces it and it never
/// needs dismissing. It carries `data-announce` rather than a role
/// ([`announced`]): this whole section is replaced on every mutation, and a
/// status inserted with the swap is not reliably heard, so the shell's
/// persistent `#wp-live` region speaks it. The toast was the rejected
/// alternative: it is an assertive alert, which is for failures.
pub fn events_section(view: &EventsView) -> Html {
    let markers: Vec<EventMarker> = view.events.iter().map(EventMarker::from).collect();
    html! {
        // `tabindex="-1"` makes the section focusable without putting it in the
        // tab order: it is where app.js parks focus when the control that
        // started a mutation left with the swap — a deleted row's Delete
        // button, or the Add button inside a disclosure that closed on success.
        section id="events-section" tabindex="-1" {
            h2 { "Events" }
            @if let Some(message) = view.flash {
                (announced(Notice::Success, html! { (message) }))
            }
            // The chips and the add button share one line. The add form is
            // the section's one action, and as a page-width accordion row it
            // read as a stray label.
            div class="wp-events-bar" {
                (kind_chips(view.kinds))
                (event_add_form(view.repo_id, view.draft, view.tz))
            }
            // Outside the collapsed <details> on purpose: the edit rows point
            // their kind inputs at this same list.
            datalist id="kind-list" { @for kind in view.kinds { option value=(kind); } }
            @if view.events.is_empty() {
                (empty_state("No events yet — add the first one above.", None))
            } @else {
                // The wrapper goes inside the section, around the table only:
                // `#events-section` is itself the swap target.
                (table_wrap(events_table(view.repo_id, view.events, view.impact)))
            }
            // Data only: app.js re-reads this island from its `htmx:afterSwap`
            // handler, which fires for the swap that delivered it.
            (json_script("events-data", &markers))
        }
    }
}

/// The kind filter row: one chip per distinct kind, plus the implicit "all".
///
/// With no kinds there is nothing to filter by, and a lone "All" would be a
/// button that does nothing, so the row is absent.
fn kind_chips(kinds: &[String]) -> Html {
    if kinds.is_empty() {
        return html! {};
    }
    html! {
        div class="wp-row wp-gap-1" role="group" aria-label="Filter events by kind" {
            (kind_chip(None))
            @for kind in kinds { (kind_chip(Some(kind))) }
        }
    }
}

/// One filter chip.
///
/// The kind travels in `data-chip-kind`, which app.js's delegated click
/// listener matches on; the "all" chip carries `data-chip-all` instead of a
/// sentinel kind, so a repo with an event kind literally called "All" cannot
/// collide with it. A user-supplied kind is ordinary attribute text — maud
/// escapes it, and there is no second (JavaScript) layer to escape for.
///
/// The chip deliberately does not reuse `data-kind`: that attribute marks the
/// table rows a kind filter hides, and matching it loosely enough to catch a
/// chip would make the chip hide itself the first time it was pressed.
///
/// `aria-pressed="true"` on every chip is the unfiltered state the page opens
/// in. Rendering the real state server-side means the client has nothing to
/// correct on load — an "off" default would flash before app.js turned it on.
fn kind_chip(kind: Option<&str>) -> Html {
    let class = format!("wp-chip {}", kind_class(&kind.map(str::to_owned)));
    html! {
        button type="button" class=(class)
            aria-pressed="true"
            data-chip-all[kind.is_none()]
            data-chip-kind=[kind] { (kind.unwrap_or("All")) }
    }
}

/// The timeline table: Date, Kind, Event, Actions.
///
/// Notes live in the Event cell under the title rather than in a column of
/// their own. A column of "notes" toggles was empty on most rows, and opening
/// one widened it and reflowed every row in the table; inside the cell,
/// opening a note only makes its own row taller. The `aria-label` names the
/// table in a screenreader's table list, where a visible caption would only
/// repeat the section's own heading.
///
/// The older rows ([`older_rows`]) carry `wp-more-row` and the table carries
/// the disclosure hook. The newest ten are the ones a reader comes to edit,
/// and 49 events made this section longer than the rest of the page together.
/// The chart markers and `#events-data` keep every event. The id is the
/// client's key for whether the reader opened the list.
///
/// Each row's impact line is worked out here from the series the view lends.
/// The whole list goes in as well, because an event that shares a window with
/// another says so instead of taking the credit alone.
fn events_table(repo_id: i64, events: &[Event], impact: Option<ImpactSeries>) -> Html {
    let older_rows = older_rows(events);
    let older = older_rows.iter().filter(|older| **older).count();
    let more = older > 0;
    html! {
        table id="wp-events-table" class="wp-events" aria-label="Events"
            data-more=[more.then_some(SHOWN_ROWS)] {
            thead {
                tr {
                    th scope="col" { "Date" }
                    th scope="col" { "Kind" }
                    th scope="col" { "Event" }
                    th scope="col" { "Actions" }
                }
            }
            tbody {
                @for (event, older) in events.iter().zip(older_rows) {
                    (event_row(
                        repo_id,
                        event,
                        older,
                        impact.and_then(|series| event_impact(series, event, events)).as_ref(),
                    ))
                }
                // Shown by `syncFilterEmpty` when the kind filter leaves no
                // row to draw: every kind muted, or every row the closed
                // list keeps. The sentence holds for both.
                // Without it the table was a bare header, which reads as a
                // repo with no events.
                tr class="wp-filter-empty" data-filter-empty hidden {
                    td colspan="4" class="wp-muted" {
                        "The kind filter hides every event here. Press All to show them."
                    }
                }
            }
            @if more {
                tfoot class="wp-more-foot" {
                    tr {
                        td colspan="4" {
                            (more_toggle(
                                &format!("Show {older} more"),
                                &closed_list_label(events),
                            ))
                        }
                    }
                }
            }
        }
    }
}

/// Which rows the client collapses: every one past the newest [`SHOWN_ROWS`]
/// of its own source.
///
/// Counted per source because releases are often the more frequent of the two.
/// Off one shared count a dozen patch releases pushed the user's own posts,
/// the rows they come to edit, out of the list the page opens on.
pub fn older_rows(events: &[Event]) -> Vec<bool> {
    let (mut typed, mut releases) = (0, 0);
    events
        .iter()
        .map(|event| {
            let seen = match event.source {
                EventSource::Owner => &mut typed,
                EventSource::GitHub => &mut releases,
            };
            *seen += 1;
            *seen > SHOWN_ROWS
        })
        .collect()
}

/// The toggle's text while the list is open: what closing it leaves, which is
/// two counts when the list holds both sources (see [`older_rows`]).
fn closed_list_label(events: &[Event]) -> String {
    let releases = events
        .iter()
        .filter(|event| event.source == EventSource::GitHub)
        .count();
    let typed = events.len() - releases;
    if typed == 0 || releases == 0 {
        return format!("Show the newest {SHOWN_ROWS} only");
    }
    let (typed, releases) = (typed.min(SHOWN_ROWS), releases.min(SHOWN_ROWS));
    format!(
        "Show the newest {typed} {} and {releases} {} only",
        plural(typed as i64, "event", "events"),
        plural(releases as i64, "release", "releases")
    )
}

/// One event as a display row. Also served on its own by the cancel button,
/// which works `older` out from the same section data, so the swapped-back
/// row is byte-identical to the one the edit form replaced.
///
/// `older` marks a row past [`SHOWN_ROWS`] for the client's disclosure. The
/// class goes after `id` and `data-kind`, which the marker code and the kind
/// filter key on.
///
/// `impact` is the "did it work" line under the title. It is muted, because
/// it annotates the event rather than being one.
///
/// A release from GitHub gets the same row without the buttons: there is no
/// stored event behind it to change, and the row says so where they would be.
pub fn event_row(repo_id: i64, event: &Event, older: bool, impact: Option<&EventImpact>) -> Html {
    let base = format!("/repos/{repo_id}/events/{}", event.id);
    let row_id = match event.source {
        EventSource::Owner => format!("event-row-{}", event.id),
        EventSource::GitHub => format!("release-row-{}", event.id),
    };
    html! {
        tr id=(row_id) data-kind=[event.kind.as_deref()]
            class=[older.then_some("wp-more-row")] {
            td { (event.date) }
            td {
                // On a phone the chip stops at its cell with an ellipsis, so
                // the title spells the kind in full.
                @if let Some(kind) = &event.kind {
                    span class=(format!("wp-chip {}", kind_class(&event.kind))) title=(kind) {
                        (kind)
                    }
                }
            }
            td {
                // Deliberately NOT re-validated here. `validate_event_url` on
                // the write path is the only thing that keeps a `javascript:`
                // value out of this href — maud escaping does not help, because
                // such a value is a perfectly valid attribute string. Every row
                // that reaches this point went through it, and so did a
                // release's link (`GhRelease::published`).
                @if let Some(url) = &event.url {
                    a href=(url) rel="noopener noreferrer" { (event.title) }
                } @else {
                    (event.title)
                }
                @if let Some(impact) = impact {
                    (impact_line(impact))
                }
                @if !event.notes.trim().is_empty() {
                    details class="wp-notes" { summary { "Notes" } (render_markdown(&event.notes)) }
                }
            }
            td {
                @match event.source {
                    EventSource::GitHub => { span class="wp-muted wp-small" { "From GitHub" } }
                    EventSource::Owner => {
                        // Each button disables itself for the life of its request: the
                        // swap that replaces it has not arrived yet, so a second press
                        // is a second request against a row that is already leaving.
                        // Delete points its indicator at the row, which `tr.htmx-request`
                        // fades — the section swap it triggers is too coarse to show
                        // which row is going.
                        // The ids are what app.js puts focus back on after the swap:
                        // `hx-disabled-elt` blurs the button at request start, so htmx's
                        // own restore has nothing to restore.
                        button type="button" class="wp-action" id=(format!("event-edit-{}", event.id))
                            hx-get=(format!("{base}/edit"))
                            hx-target="closest tr"
                            hx-swap="outerHTML"
                            hx-disabled-elt="this" { "Edit" (row_context(event)) }
                        // The prompt names the event and says the delete is final. The
                        // `data-confirm-*` hooks give the dialog a heading to match and
                        // a danger-styled "Delete" in place of "Confirm / Confirm".
                        button type="button" class="wp-action wp-action-danger"
                            id=(format!("event-del-{}", event.id))
                            hx-delete=(base)
                            hx-confirm=(format!(
                                "Delete “{}” ({})? This cannot be undone.",
                                event.title, event.date
                            ))
                            data-confirm-title="Delete event"
                            data-confirm-label="Delete"
                            data-confirm-danger
                            hx-target="#events-section"
                            hx-swap="outerHTML"
                            hx-disabled-elt="this"
                            hx-indicator="closest tr" { "Delete" (row_context(event)) }
                    }
                }
            }
        }
    }
}

/// The event a row's buttons act on, spoken but not shown.
///
/// A screenreader lists buttons by name, and a column of identical "Edit"
/// and "Delete" says nothing about which row each acts on once the reader
/// reaches it by Tab. The visible label stays one word, because the row
/// already shows the title and date beside it.
fn row_context(event: &Event) -> Html {
    html! {
        span class="wp-visually-hidden" { " " (event.title) ", " (event.date) }
    }
}

#[cfg(test)]
mod tests {
    use super::super::event_form_row;
    use super::super::testing::{at, dated, events_view, from_github};
    use super::*;

    #[test]
    fn a_flash_renders_once_as_a_polite_notice() {
        let kinds = ["hn".to_owned()];
        let view = EventsView {
            flash: Some("Event added."),
            ..events_view(&[], &kinds)
        };
        let out = events_section(&view).into_string();
        // No role: a status inserted with the swap is not reliably heard.
        // `data-announce` hands the text to the shell's `#wp-live` instead.
        assert_eq!(
            out.matches(r#"<p class="wp-notice wp-notice-success" data-announce>Event added.</p>"#)
                .count(),
            1,
            "out was {out}"
        );
        assert!(!out.contains(r#"role="status""#), "out was {out}");
        // The chips and the add button share the bar.
        assert!(
            out.contains(r#"<div class="wp-events-bar"><div class="wp-row wp-gap-1" role="group""#),
            "out was {out}"
        );
        let quiet = events_section(&events_view(&[], &[])).into_string();
        assert!(!quiet.contains("wp-notice"), "quiet was {quiet}");
    }

    #[test]
    fn events_section_emits_markers_even_when_empty() {
        let out = events_section(&events_view(&[], &[])).into_string();
        assert!(out.contains(r#"id="events-data">[]<"#), "out was {out}");
        // The island is data; the swap that delivers it is what tells app.js
        // to re-read it. No inline script rides along.
        assert!(!out.contains("<script>"), "out was {out}");
        assert!(!out.contains("watchpost."), "out was {out}");
        assert!(
            out.contains(
                r#"<div class="wp-empty"><p>No events yet — add the first one above.</p></div>"#
            ),
            "out was {out}"
        );
        // The add form is reachable on a repo with no events at all.
        assert!(
            out.contains(r#"<summary><span aria-hidden="true">+ </span>Add event</summary>"#),
            "out was {out}"
        );
    }

    #[test]
    fn row_actions_disable_themselves_and_delete_dims_its_row() {
        let event = Event {
            id: 7,
            repo_id: 1,
            date: "2026-08-10".into(),
            title: "Launch".into(),
            notes: String::new(),
            url: None,
            kind: None,
            created_at: String::new(),
            updated_at: String::new(),
            source: EventSource::Owner,
        };
        let out = event_row(1, &event, false, None).into_string();
        // Both actions: a second click during the first is a second request.
        assert_eq!(
            out.matches(r#"hx-disabled-elt="this""#).count(),
            2,
            "out was {out}"
        );
        // Delete replaces the whole section, so the row it removes is what
        // should look busy — `tr.htmx-request` dims it.
        assert_eq!(
            out.matches(r#"hx-indicator="closest tr""#).count(),
            1,
            "out was {out}"
        );
        // The prompt names what is about to go and says it is final; the
        // hooks give the dialog a matching heading and a danger "Delete".
        assert!(
            out.contains(concat!(
                r#"hx-confirm="Delete “Launch” (2026-08-10)? This cannot be undone." "#,
                r#"data-confirm-title="Delete event" data-confirm-label="Delete" data-confirm-danger "#,
                r##"hx-target="#events-section""##
            )),
            "out was {out}"
        );
    }

    #[test]
    fn every_swapping_control_carries_the_id_focus_comes_back_to() {
        // These ids are not decoration. Each of these controls disables itself
        // for the life of its request, which blurs it, so htmx's own focus
        // restore has nothing left to work with — app.js records the id at
        // request start and focuses it again once the swap has settled. A
        // control that loses its id silently drops the reader at the top of the
        // document on every press.
        let event = Event {
            id: 7,
            repo_id: 1,
            date: "2026-08-10".into(),
            title: "Launch".into(),
            notes: String::new(),
            url: None,
            kind: None,
            created_at: String::new(),
            updated_at: String::new(),
            source: EventSource::Owner,
        };
        let row = event_row(1, &event, false, None).into_string();
        assert!(row.contains(r#"id="event-edit-7""#), "row was {row}");
        assert!(row.contains(r#"id="event-del-7""#), "row was {row}");

        let form = event_form_row(1, 7, &EventDraft::default()).into_string();
        assert!(form.contains(r#"id="event-save-7""#), "form was {form}");
        assert!(form.contains(r#"id="event-cancel-7""#), "form was {form}");

        let section = events_section(&events_view(std::slice::from_ref(&event), &[])).into_string();
        assert!(
            section.contains(r#"id="event-add-submit""#),
            "section was {section}"
        );
        // Where focus lands when the control itself left with the swap: a
        // deleted row's Delete button, or the Add button once its disclosure
        // closes. Focusable only programmatically — the section must not become
        // a stop on the way through the page with Tab.
        assert!(
            section.starts_with(r#"<section id="events-section" tabindex="-1">"#),
            "section was {section}"
        );
    }

    #[test]
    fn a_hostile_kind_cannot_break_out_of_the_chip_attribute() {
        // Quote, backslash, apostrophe, a newline and a tag: the kind is
        // attribute text now, so maud's escaping is the whole defence.
        let kinds = vec!["\"'\\\n<x>".to_owned()];
        let out = events_section(&events_view(&[], &kinds)).into_string();

        let kind = out
            .split(r#"data-chip-kind=""#)
            .nth(1)
            .expect("the hostile kind renders a chip")
            .split('"')
            .next()
            .unwrap();
        // No raw `"` survived to close the attribute early, and the quote is
        // there in escaped form rather than dropped.
        assert!(kind.contains("&quot;"), "kind attribute was {kind}");
        assert!(!kind.contains('"'), "kind attribute was {kind}");
        assert!(!out.contains("<x>"), "out was {out}");
        // Nothing about a chip is executable any more.
        assert!(!out.contains("onclick"), "out was {out}");
    }

    #[test]
    fn chips_carry_their_kind_and_open_pressed() {
        let kinds = vec!["release".to_owned()];
        let out = events_section(&events_view(&[], &kinds)).into_string();

        // The reset chip is told apart by its own attribute, not by its label
        // or its position, so a kind called "All" cannot impersonate it.
        assert!(
            out.contains(
                r#"<button type="button" class="wp-chip wp-kind-none" aria-pressed="true" data-chip-all>All</button>"#
            ),
            "out was {out}"
        );
        assert!(
            out.contains(r#"aria-pressed="true" data-chip-kind="release">release</button>"#),
            "out was {out}"
        );
        // Unfiltered is the state the page opens in: every chip renders
        // pressed, so app.js has nothing to correct on load.
        assert_eq!(out.matches(r#"aria-pressed="true""#).count(), 2, "{out}");
        assert!(!out.contains(r#"aria-pressed="false""#), "out was {out}");
    }

    #[test]
    fn a_section_without_kinds_has_no_filter_row() {
        let out = events_section(&events_view(&numbered_events(1), &[])).into_string();
        assert!(!out.contains("data-chip-all"), "out was {out}");
        assert!(!out.contains("Filter events by kind"), "out was {out}");
    }

    /// The server renders everything showing, so the message waits `hidden`
    /// for the client, and takes no `data-kind` the filter could match.
    #[test]
    fn the_table_carries_a_hidden_row_for_a_filter_that_leaves_nothing() {
        let out =
            events_section(&events_view(&numbered_events(1), &["hn".to_owned()])).into_string();
        assert!(
            out.contains(
                r#"<tr class="wp-filter-empty" data-filter-empty hidden><td colspan="4" class="wp-muted">The kind filter hides every event here. Press All to show them.</td></tr></tbody>"#
            ),
            "out was {out}"
        );
    }

    #[test]
    fn a_kind_called_all_gets_its_own_chip() {
        let kinds = vec!["All".to_owned()];
        let out = events_section(&events_view(&[], &kinds)).into_string();

        assert!(
            out.contains(r#"data-chip-kind="All">All</button>"#),
            "{out}"
        );
        assert_eq!(out.matches("data-chip-all").count(), 1, "out was {out}");
    }

    /// On a phone the row's chip stops at its cell with an ellipsis
    /// ("newsletter" reads "new…"), so the chip's title spells the kind in
    /// full. A user-supplied kind is attribute text there too, escaped by maud.
    #[test]
    fn a_row_chip_carries_its_full_kind_as_a_title() {
        let mut event = Event {
            id: 7,
            repo_id: 1,
            date: "2026-08-10".into(),
            title: "Issue 12".into(),
            notes: String::new(),
            url: None,
            kind: Some("newsletter".into()),
            created_at: String::new(),
            updated_at: String::new(),
            source: EventSource::Owner,
        };
        let out = event_row(1, &event, false, None).into_string();
        let class = kind_class(&event.kind);
        assert!(
            out.contains(&format!(
                r#"<span class="wp-chip {class}" title="newsletter">newsletter</span>"#
            )),
            "out was {out}"
        );

        event.kind = Some("\"'<x>".into());
        let out = event_row(1, &event, false, None).into_string();
        assert!(
            out.contains(r#"title="&quot;'&lt;x&gt;">&quot;'&lt;x&gt;</span>"#),
            "out was {out}"
        );
        assert!(!out.contains("<x>"), "out was {out}");

        // A row with no kind has no chip, so no title either.
        event.kind = None;
        let out = event_row(1, &event, false, None).into_string();
        assert!(!out.contains("wp-chip"), "out was {out}");
        assert!(!out.contains(" title="), "out was {out}");
    }

    #[test]
    fn a_row_links_its_title_and_hides_notes_behind_a_disclosure() {
        let event = Event {
            id: 7,
            repo_id: 1,
            date: "2026-08-10".into(),
            title: "Launch".into(),
            notes: "**bold**".into(),
            url: Some("https://example.com/x".into()),
            kind: Some("release".into()),
            created_at: String::new(),
            updated_at: String::new(),
            source: EventSource::Owner,
        };
        let out = event_row(1, &event, false, None).into_string();
        assert!(
            out.starts_with(r#"<tr id="event-row-7" data-kind="release""#),
            "{out}"
        );
        assert!(
            out.contains(r#"<a href="https://example.com/x" rel="noopener noreferrer">Launch</a>"#),
            "out was {out}"
        );
        // Notes sit under the title, in the same cell: opening one grows its
        // own row instead of widening a column for every row.
        assert!(
            out.contains(concat!(
                r#"rel="noopener noreferrer">Launch</a>"#,
                r#"<details class="wp-notes"><summary>Notes</summary>"#
            )),
            "out was {out}"
        );
        assert_eq!(out.matches("<td").count(), 4, "out was {out}");
        assert!(out.contains("<strong>bold</strong>"), "out was {out}");

        // The edit row keeps the id, so a marker click still finds it, and
        // drops the kind, so a muted kind cannot hide a row being corrected.
        let form = event_form_row(1, event.id, &EventDraft::from(&event)).into_string();
        assert!(
            form.starts_with(r#"<tr id="event-row-7" class="wp-edit-row">"#),
            "form was {form}"
        );
        assert!(
            form.contains(r#"hx-include="closest tr""#),
            "form was {form}"
        );
        // A clean edit row carries no leftover messages.
        assert!(!form.contains(r#"role="alert""#), "form was {form}");
        assert!(!form.contains("aria-invalid"), "form was {form}");
        assert!(form.contains(r#"id="ev-7-title""#), "form was {form}");
        // Four cells like the display row, the notes under title and link.
        assert_eq!(form.matches("<td").count(), 4, "form was {form}");
        let event_cell = form.split("<td").nth(3).expect("a third cell");
        assert!(event_cell.contains(r#"id="ev-7-title""#), "form was {form}");
        assert!(event_cell.contains(r#"id="ev-7-notes""#), "form was {form}");
        // The action buttons are addressable, so a busy state can name them.
        assert!(
            form.contains(r#"id="event-save-7" data-save hx-put="#),
            "form was {form}"
        );
        assert!(form.contains(r#"id="event-cancel-7""#), "form was {form}");
    }

    /// A column of identical "Edit" and "Delete" says nothing about which
    /// event a button acts on once it is reached by Tab; Delete must not look
    /// like Edit; and only the edit row's Save keeps the primary fill.
    #[test]
    fn row_buttons_name_their_event_and_delete_reads_as_destructive() {
        let event = Event {
            id: 7,
            repo_id: 1,
            date: "2026-09-01".into(),
            title: "r/ajatt".into(),
            notes: String::new(),
            url: None,
            kind: Some("reddit".into()),
            created_at: String::new(),
            updated_at: String::new(),
            source: EventSource::Owner,
        };
        let out = event_row(1, &event, false, None).into_string();
        assert!(
            out.contains(
                r#">Edit<span class="wp-visually-hidden"> r/ajatt, 2026-09-01</span></button>"#
            ),
            "out was {out}"
        );
        assert!(
            out.contains(
                r#">Delete<span class="wp-visually-hidden"> r/ajatt, 2026-09-01</span></button>"#
            ),
            "out was {out}"
        );
        assert!(
            out.contains(r#"class="wp-action wp-action-danger" id="event-del-7""#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"class="wp-action" id="event-edit-7""#),
            "out was {out}"
        );

        let form = event_form_row(1, 7, &EventDraft::from(&event)).into_string();
        assert!(
            form.contains(r#"class="wp-action wp-action-primary" id="event-save-7""#),
            "form was {form}"
        );
        assert!(
            form.contains(r#"class="wp-action" id="event-cancel-7""#),
            "form was {form}"
        );

        let section = events_section(&events_view(std::slice::from_ref(&event), &[])).into_string();
        assert!(
            section
                .contains(r#"<table id="wp-events-table" class="wp-events" aria-label="Events">"#),
            "section was {section}"
        );
        assert!(
            !section.contains(r#"<th scope="col">Notes</th>"#),
            "{section}"
        );
    }

    /// `n` events, newest first as the query returns them, all of kind "hn".
    fn numbered_events(n: i64) -> Vec<Event> {
        (1..=n)
            .map(|id| Event {
                id,
                repo_id: 1,
                date: format!("2026-08-{:02}", 28 - id),
                title: format!("Event {id}"),
                notes: String::new(),
                url: None,
                kind: Some("hn".into()),
                created_at: String::new(),
                updated_at: String::new(),
                source: EventSource::Owner,
            })
            .collect()
    }

    #[test]
    fn events_past_the_newest_ten_carry_the_disclosure_hook() {
        let events = numbered_events(12);
        let out = events_section(&events_view(&events, &[])).into_string();
        assert!(
            out.contains(
                r#"<table id="wp-events-table" class="wp-events" aria-label="Events" data-more="10">"#
            ),
            "out was {out}"
        );
        // Ids and kinds are untouched; the class rides after them.
        assert!(
            out.contains(r#"<tr id="event-row-10" data-kind="hn">"#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<tr id="event-row-11" data-kind="hn" class="wp-more-row">"#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<tr id="event-row-12" data-kind="hn" class="wp-more-row">"#),
            "out was {out}"
        );
        assert_eq!(out.matches("wp-more-row").count(), 2, "out was {out}");
        assert!(
            out.contains(concat!(
                r#"<td colspan="4"><button type="button" class="secondary outline wp-more-toggle" data-more-toggle "#,
                r#"data-more-show="Show 2 more" data-more-hide="Show the newest 10 only""#
            )),
            "out was {out}"
        );
        // The chart markers keep every event, collapsed or not.
        assert_eq!(
            out.matches(r#""title":"Event "#).count(),
            12,
            "out was {out}"
        );
    }

    /// Nothing on the row can change what GitHub says, and its marker names it
    /// apart from an event with the same id.
    #[test]
    fn a_release_row_links_out_and_offers_no_edit() {
        let events = [from_github(7, "2026-08-02"), dated(7, "2026-08-01")];
        let out = events_section(&events_view(&events, &[])).into_string();
        let row = &out[at(&out, r#"<tr id="release-row-7""#)..at(&out, r#"<tr id="event-row-7""#)];
        assert!(row.contains(r#"data-kind="release""#), "row was {row}");
        assert!(
            row.contains(r#"<a href="https://github.com/o/r/releases/tag/v7""#),
            "row was {row}"
        );
        assert!(row.contains("From GitHub"), "row was {row}");
        assert!(!row.contains("<button"), "row was {row}");
        assert!(
            out.contains(concat!(
                r#"[{"id":7,"date":"2026-08-02","kind":"release","title":"v7","release":true},"#,
                r#"{"id":7,"date":"2026-08-01","kind":null,"title":"#
            )),
            "out was {out}"
        );
    }

    #[test]
    fn frequent_releases_do_not_collapse_the_users_own_events() {
        let mut events: Vec<Event> = (0..12).map(|i| from_github(i, "2026-09-01")).collect();
        events.extend(numbered_events(10));
        let out = events_section(&events_view(&events, &[])).into_string();
        assert_eq!(out.matches("wp-more-row").count(), 2, "out was {out}");
        assert!(!out[at(&out, "event-row-1\"")..].contains("wp-more-row"));
        assert!(
            out.contains(concat!(
                r#"data-more-show="Show 2 more" "#,
                r#"data-more-hide="Show the newest 10 events and 10 releases only""#
            )),
            "out was {out}"
        );
    }

    #[test]
    fn ten_events_or_fewer_render_no_toggle() {
        let events = numbered_events(10);
        let out = events_section(&events_view(&events, &[])).into_string();
        assert!(
            out.contains(r#"<table id="wp-events-table" class="wp-events" aria-label="Events">"#),
            "out was {out}"
        );
        assert!(!out.contains("data-more"), "out was {out}");
        assert!(!out.contains("wp-more"), "out was {out}");
    }

    #[test]
    fn the_closed_list_counts_only_the_rows_it_has() {
        let mut events = numbered_events(11);
        events.push(from_github(1, "2026-08-01"));
        assert_eq!(
            closed_list_label(&events),
            "Show the newest 10 events and 1 release only"
        );
    }
}
