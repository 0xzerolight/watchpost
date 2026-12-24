//! The Traffic sources section: the referrer and path tables and their sorting.

use maud::{Html, html};

use super::{RepoView, SHOWN_ROWS, first_observed, more_toggle};
use crate::routes::html::{ALL_DAYS, date_stamp, empty_row, grouped, table_wrap};
use crate::types::{PopularItem, PopularKind};

/// The three sort indicators. Inline SVG rather than arrow characters: `↕`
/// renders as an emoji on some platforms, and `▲`/`▼` sit on a different
/// baseline and weight in every font that has them. One stroked chevron each,
/// sized in `em` by `.wp-sort-icon` so they track the header's text.
///
/// The path data is factored out because the tests assert on it — an icon that
/// silently became the wrong direction would otherwise still match on its
/// wrapper.
const SORT_ASC_PATH: &str = r#"<path d="M2.5 8 6 4.5 9.5 8"/>"#;
const SORT_DESC_PATH: &str = r#"<path d="M2.5 4.5 6 8 9.5 4.5"/>"#;
/// The idle pair needs a wider gap than the halves of the active chevron: at
/// the size these render, two chevrons a stroke-width apart close up into a
/// diamond instead of reading as one arrow above another.
const SORT_IDLE_PATH: &str = r#"<path d="M3 4.5 6 1.5 9 4.5M3 7.5 6 10.5 9 7.5"/>"#;

// ---------------------------------------------------------------------------
// Popular table sorting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    /// The referrer or path column.
    Name,
    Count,
    Uniques,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sort {
    pub key: SortKey,
    pub dir: SortDir,
}

impl SortKey {
    /// The query-parameter spelling. The name column is `referrer` on one table
    /// and `path` on the other, so it depends on the kind.
    fn param(self, kind: PopularKind) -> &'static str {
        match self {
            SortKey::Name => match kind {
                PopularKind::Referrers => "referrer",
                PopularKind::Paths => "path",
            },
            SortKey::Count => "count",
            SortKey::Uniques => "uniques",
        }
    }

    /// Which way a column sorts the first time it is clicked: names read best
    /// alphabetically, numbers biggest-first.
    fn default_dir(self) -> SortDir {
        match self {
            SortKey::Name => SortDir::Asc,
            SortKey::Count | SortKey::Uniques => SortDir::Desc,
        }
    }
}

impl SortDir {
    fn param(self) -> &'static str {
        match self {
            SortDir::Asc => "asc",
            SortDir::Desc => "desc",
        }
    }

    /// The `aria-sort` value for the column currently sorted by.
    fn aria(self) -> &'static str {
        match self {
            SortDir::Asc => "ascending",
            SortDir::Desc => "descending",
        }
    }

    fn flip(self) -> SortDir {
        match self {
            SortDir::Asc => SortDir::Desc,
            SortDir::Desc => SortDir::Asc,
        }
    }
}

impl Sort {
    /// Parse `rsort`/`rdir` (or `psort`/`pdir`) off the query string.
    ///
    /// An allowlist, not a parse: anything unrecognised — including a value
    /// meant for the other table — falls back to the default ordering rather
    /// than rejecting the request, because these parameters reach the server
    /// from bookmarks and hand-edited URLs as much as from the table's own
    /// links.
    pub fn parse(kind: PopularKind, sort: Option<&str>, dir: Option<&str>) -> Sort {
        let key = match sort {
            Some(s) if s == SortKey::Name.param(kind) => SortKey::Name,
            Some("uniques") => SortKey::Uniques,
            _ => SortKey::Count,
        };
        let dir = match dir {
            Some("asc") => SortDir::Asc,
            Some("desc") => SortDir::Desc,
            _ => key.default_dir(),
        };
        Sort { key, dir }
    }

    /// Order the rows in place. Sorting happens here rather than in SQL: the
    /// lists are the handful of referrers and paths GitHub reports, and one
    /// ordering rule beats three interpolated `ORDER BY` variants.
    ///
    /// Names compare without regard to case, then by the raw name so the
    /// order stays total. A byte-wise compare put every capitalised referrer
    /// (Bing, DuckDuckGo, Google) ahead of every lower-case one.
    pub fn apply(self, rows: &mut [PopularItem]) {
        let by_name = |a: &PopularItem, b: &PopularItem| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        };
        rows.sort_by(|a, b| {
            let primary = match self.key {
                SortKey::Name => by_name(a, b),
                SortKey::Count => a.count.cmp(&b.count),
                SortKey::Uniques => a.uniques.cmp(&b.uniques),
            };
            let ordered = match self.dir {
                SortDir::Asc => primary,
                SortDir::Desc => primary.reverse(),
            };
            // Ties resolve by name in both directions, so a re-sort of equal
            // values never shuffles rows around.
            ordered.then_with(|| by_name(a, b))
        });
    }
}

/// Everything the popular tables need to rebuild their own links: the repo and
/// both tables' current sorts (a link carries the other table's state too, so
/// `hx-replace-url` never drops it from the address bar).
///
/// `days` is pure URL state: the tables themselves are all-time and ignore it,
/// but `hx-replace-url` rewrites the whole address bar, so a sort link that
/// dropped it would make a reload after sorting forget the charts' zoom.
#[derive(Debug, Clone, Copy)]
pub struct PopularParams<'a> {
    pub repo_id: i64,
    /// `owner/name`. Every path row starts with it, and the paths table shows
    /// what comes after.
    pub repo_name: &'a str,
    pub refs_sort: Sort,
    pub paths_sort: Sort,
    /// The currently selected chart period, [`ALL_DAYS`] when default.
    pub days: i64,
}

impl PopularParams<'_> {
    fn sort(self, kind: PopularKind) -> Sort {
        match kind {
            PopularKind::Referrers => self.refs_sort,
            PopularKind::Paths => self.paths_sort,
        }
    }

    /// The URL that sorts `kind` by `key`: clicking the active column flips its
    /// direction, any other column starts at its own default.
    fn sort_url(self, kind: PopularKind, key: SortKey) -> String {
        let current = self.sort(kind);
        let dir = if current.key == key {
            current.dir.flip()
        } else {
            key.default_dir()
        };
        let next = Sort { key, dir };
        let (refs, paths) = match kind {
            PopularKind::Referrers => (next, self.paths_sort),
            PopularKind::Paths => (self.refs_sort, next),
        };
        let mut url = format!(
            "/repos/{}?rsort={}&rdir={}&psort={}&pdir={}",
            self.repo_id,
            refs.key.param(PopularKind::Referrers),
            refs.dir.param(),
            paths.key.param(PopularKind::Paths),
            paths.dir.param(),
        );
        // The default period stays out of the URL, so the address only names a
        // period the user actually picked.
        if self.days != ALL_DAYS {
            url.push_str(&format!("&days={}", self.days));
        }
        url
    }
}

/// The traffic-source tables: where views came from, and which pages they
/// landed on.
///
/// All-time, independently of the chart period. The lists are short, and
/// GitHub's own referrer data is already a rolling fortnight, so slicing them
/// again by the charts' zoom mostly emptied them. That choice used to be
/// invisible: the tile above followed the period and these did not, under a
/// heading that repeated the tile's "Views". So the note under the heading
/// says it, and says what the uniques column is. Its date is the first observed
/// day of views in the payload this page already ships, rather than a query of
/// its own. A repo with none leaves the date out instead of inventing one.
///
/// The `.wp-split` wrapper is the section's, outside both tables. A sort swaps
/// a table's own `outerHTML`, so a wrapper inside the fragment would nest a
/// fresh grid per click.
pub(super) fn popular_section(view: &RepoView) -> Html {
    let since = first_observed(&view.payload.labels, &view.payload.series.views_count);
    html! {
        section {
            h2 { "Traffic sources" }
            p class="wp-section-note wp-muted wp-small" {
                "All time"
                @if let Some(first) = since {
                    " since " (date_stamp(first))
                }
                ", not affected by the period above. Uniques is a peak, never a total."
            }
            div class="wp-split" {
                (table_wrap(popular_table(PopularKind::Referrers, view.referrers, &view.popular)))
                (table_wrap(popular_table(PopularKind::Paths, view.paths, &view.popular)))
            }
        }
    }
}

/// One sortable table. Its own `id` is the swap target, so the table element
/// must be the fragment's root. The caption carries the heading (an `<h3>`,
/// so heading navigation reaches both tables) rather than a heading outside
/// it, which a swap would leave behind.
///
/// Every row renders. Rows past [`SHOWN_ROWS`] carry `wp-more-row`, and the
/// table carries `data-more` plus a toggle that ships `hidden`. The client
/// collapses those rows and shows the toggle, so with JavaScript off the
/// table is whole. A sort re-renders the hook along with the rows.
pub fn popular_table(kind: PopularKind, rows: &[PopularItem], params: &PopularParams) -> Html {
    let (caption, name_label) = match kind {
        PopularKind::Referrers => ("Referrers", "Referrer"),
        PopularKind::Paths => ("Paths", "Path"),
    };
    let sort = params.sort(kind);
    let more = rows.len() > SHOWN_ROWS;
    // The bars' scale: the largest count among the rows rendered, whatever
    // order they are in.
    let largest = rows.iter().map(|row| row.count).max().unwrap_or(0);
    html! {
        table id=(table_id(kind)) class="wp-num-table" data-more=[more.then_some(SHOWN_ROWS)] {
            caption { h3 { (caption) } }
            thead {
                tr {
                    (sort_th(kind, SortKey::Name, name_label, sort, params))
                    (sort_th(kind, SortKey::Count, "Views", sort, params))
                    (sort_th(kind, SortKey::Uniques, "Peak uniques", sort, params))
                }
            }
            tbody {
                @if rows.is_empty() {
                    (empty_row(3, "Nothing recorded yet."))
                }
                @for (i, row) in rows.iter().enumerate() {
                    tr class=[(i >= SHOWN_ROWS).then_some("wp-more-row")] {
                        (name_cell(kind, row, params.repo_name, share_step(row.count, largest)))
                        td { (grouped(row.count)) }
                        td { (grouped(row.uniques)) }
                    }
                }
            }
            @if more {
                tfoot class="wp-more-foot" {
                    tr {
                        td colspan="3" {
                            (more_toggle(
                                &format!("Show all {}", rows.len()),
                                &format!("Show top {SHOWN_ROWS}"),
                            ))
                        }
                    }
                }
            }
        }
    }
}

/// A row's label cell.
///
/// A path is shown relative to the repo, because every one of them starts with
/// the `/owner/name` this page is about; the full path stays in `title`.
/// GitHub's own title for the page goes on a second line only when it says
/// something the path does not. For most rows it is the path again.
///
/// The cell also carries the row's share bar (see [`share_step`]). The class
/// comes first, so the `title` and the text stay together for anyone reading
/// the markup.
fn name_cell(kind: PopularKind, row: &PopularItem, repo_name: &str, share: i64) -> Html {
    let bar = format!("wp-bar-cell wp-share-{share}");
    match kind {
        PopularKind::Referrers => html! { td class=(bar) { (row.name) } },
        PopularKind::Paths => {
            let shown = relative_path(&row.name, repo_name);
            let title = row.title.as_deref().filter(|title| says_more(title, shown));
            html! {
                td class=(bar) title=(row.name) {
                    (shown)
                    @if let Some(title) = title {
                        br;
                        span class="wp-muted wp-small" { (title) }
                    }
                }
            }
        }
    }
}

/// `path` with its leading `/{repo_name}` taken off, matched without regard to
/// case as GitHub matches it; the repo root reads `/`. A path under some other
/// prefix (a renamed repo's old name, or a sibling whose name merely starts
/// the same) comes back whole.
fn relative_path<'a>(path: &'a str, repo_name: &str) -> &'a str {
    let end = repo_name.len() + 1;
    let under_repo = path.starts_with('/')
        && path
            .get(1..end)
            .is_some_and(|name| name.eq_ignore_ascii_case(repo_name));
    if !under_repo {
        return path;
    }
    match &path[end..] {
        "" => "/",
        rest if rest.starts_with('/') => rest,
        _ => path,
    }
}

/// Whether GitHub's page title adds anything to the path shown. It does not
/// when it is the same path, with or without its leading slash.
fn says_more(title: &str, shown: &str) -> bool {
    title.trim_start_matches('/') != shown.trim_start_matches('/')
}

/// A row's share of the largest count among the rows shown, in twentieths
/// (5% steps): the `wp-share-N` class its bar is drawn with.
///
/// A class rather than a width, because the CSP allows no `style` attribute,
/// and a bar needs no finer grain than 5%. Rounded up, so a row with any
/// traffic at all shows a sliver rather than looking like one with none.
/// Relative to the rows rendered rather than to anything stored, so no
/// number on the page changes.
fn share_step(count: i64, largest: i64) -> i64 {
    if count <= 0 || largest <= 0 {
        return 0;
    }
    let scaled = count.saturating_mul(20);
    let step = scaled / largest + i64::from(scaled % largest != 0);
    step.min(20)
}

/// The table element's `id`. Also the sort links' swap target and the stem of
/// their own ids, so all three are the same string by construction.
fn table_id(kind: PopularKind) -> &'static str {
    match kind {
        PopularKind::Referrers => "refs-table",
        PopularKind::Paths => "paths-table",
    }
}

/// A sortable header cell. The link is a real `href` as well as an `hx-get`, so
/// the column still sorts with htmx unavailable, and `aria-sort` tells a
/// screenreader which column the table is ordered by.
///
/// `data-sort-link` is how `assets/app.js` finds these to re-point them at the
/// period showing now: the URLs are built here from the period the page was
/// requested at, but zooming the charts is client-side and never comes back
/// through this function.
///
/// The indicator is the table rather than the link: `table.htmx-request tbody`
/// fades exactly the rows the swap is about to replace, so a slow sort looks
/// like work instead of like a click that did nothing. Nothing is disabled — a
/// link cannot be, and re-sorting mid-request only re-sorts.
///
/// The icon is `aria-hidden`: `aria-sort` on the cell already announces the
/// ordering, and a screenreader reading "down chevron" after the column name
/// would say it twice. Every column carries one — a dimmed double chevron on
/// the inactive ones is what says the other columns are sortable at all, and
/// rendering it always means the header row does not reflow when the sort
/// moves.
fn sort_th(
    kind: PopularKind,
    key: SortKey,
    label: &str,
    current: Sort,
    params: &PopularParams,
) -> Html {
    let url = params.sort_url(kind, key);
    let table = table_id(kind);
    let active = current.key == key;
    let aria = active.then(|| current.dir.aria());
    let (icon_class, path) = match (active, current.dir) {
        (false, _) => ("wp-sort-icon wp-sort-idle", SORT_IDLE_PATH),
        (true, SortDir::Asc) => ("wp-sort-icon", SORT_ASC_PATH),
        (true, SortDir::Desc) => ("wp-sort-icon", SORT_DESC_PATH),
    };
    html! {
        th scope="col" aria-sort=[aria] {
            a id=(format!("sort-{table}-{}", key.param(kind)))
                data-sort-link
                href=(url)
                hx-get=(url)
                hx-target=(format!("#{table}"))
                hx-swap="outerHTML"
                hx-replace-url="true"
                hx-indicator="closest table" {
                    (label)
                    svg class=(icon_class) viewBox="0 0 12 12"
                        aria-hidden="true" focusable="false" {
                            (Html::from_already_escaped_const(path))
                        }
                }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{at, params};
    use super::*;

    fn item(name: &str, count: i64, uniques: i64) -> PopularItem {
        PopularItem {
            name: name.to_owned(),
            title: None,
            count,
            uniques,
        }
    }

    #[test]
    fn sort_parse_defaults_to_count_descending() {
        let sort = Sort::parse(PopularKind::Referrers, None, None);
        assert_eq!(
            sort,
            Sort {
                key: SortKey::Count,
                dir: SortDir::Desc
            }
        );
    }

    #[test]
    fn sort_parse_allowlists_both_parameters() {
        // A path column name on the referrer table is not a referrer column.
        let sort = Sort::parse(PopularKind::Referrers, Some("path"), Some("asc"));
        assert_eq!(sort.key, SortKey::Count);
        assert_eq!(sort.dir, SortDir::Asc);
        // Junk direction takes the column's default, not the request's.
        let sort = Sort::parse(PopularKind::Paths, Some("path"), Some("sideways"));
        assert_eq!(sort.key, SortKey::Name);
        assert_eq!(sort.dir, SortDir::Asc);
        let sort = Sort::parse(PopularKind::Paths, Some("' OR 1=1 --"), None);
        assert_eq!(sort.key, SortKey::Count);
    }

    #[test]
    fn sort_apply_orders_and_breaks_ties_by_name() {
        let mut rows = vec![item("b", 5, 1), item("a", 5, 9), item("c", 20, 2)];
        Sort {
            key: SortKey::Count,
            dir: SortDir::Desc,
        }
        .apply(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["c", "a", "b"]);

        Sort {
            key: SortKey::Uniques,
            dir: SortDir::Asc,
        }
        .apply(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["b", "c", "a"]);
    }

    #[test]
    fn clicking_the_active_column_flips_only_that_table() {
        let params = params();
        // Referrers are on count/desc; clicking count asks for asc, and the
        // paths table's own state rides along untouched.
        let url = params.sort_url(PopularKind::Referrers, SortKey::Count);
        assert!(url.contains("rsort=count&rdir=asc"), "url was {url}");
        assert!(url.contains("psort=count&pdir=desc"), "url was {url}");
        // The default period stays out of the URL.
        assert!(url.starts_with("/repos/1?rsort="), "url was {url}");
        assert!(!url.contains("days="), "url was {url}");

        // A different column starts at its own default instead of flipping.
        let url = params.sort_url(PopularKind::Referrers, SortKey::Name);
        assert!(url.contains("rsort=referrer&rdir=asc"), "url was {url}");
    }

    #[test]
    fn sort_links_preserve_a_selected_period() {
        // hx-replace-url rewrites the whole address bar, so a sort link must
        // re-state the chart zoom or a reload after sorting reopens at All.
        let params = PopularParams {
            days: 90,
            ..params()
        };
        let url = params.sort_url(PopularKind::Paths, SortKey::Uniques);
        assert!(url.contains("&days=90"), "url was {url}");
    }

    #[test]
    fn tables_are_captioned_by_what_they_list() {
        // An h3 inside the caption: heading navigation reaches each table,
        // and the table is still the root a sort swap replaces.
        let refs = popular_table(PopularKind::Referrers, &[], &params()).into_string();
        assert!(
            refs.contains("<caption><h3>Referrers</h3></caption>"),
            "was {refs}"
        );

        let paths = popular_table(PopularKind::Paths, &[], &params()).into_string();
        assert!(
            paths.contains("<caption><h3>Paths</h3></caption>"),
            "was {paths}"
        );
        // "Popular" was an adjective doing a heading's job; the section above
        // these two tables now says what the numbers are.
        assert!(!paths.contains("Popular"), "was {paths}");
        // A peak, never a total: the header says which.
        assert!(paths.contains("Peak uniques<svg"), "was {paths}");
    }

    #[test]
    fn an_empty_table_still_renders_its_swap_target() {
        let out = popular_table(PopularKind::Referrers, &[], &params()).into_string();
        // Column headers carry no tooltips: the numbers are labelled, and a
        // paragraph of caveat on a hover is not how a one-user dashboard
        // explains itself.
        assert!(!out.contains("data-tooltip"), "out was {out}");
        // An empty table still renders its swap target, and says why it is
        // empty across the full width of the columns it has.
        assert!(
            out.starts_with(r#"<table id="refs-table" class="wp-num-table"><caption>"#),
            "out was {out}"
        );
        // Nothing to disclose in an empty table.
        assert!(!out.contains("<tfoot"), "out was {out}");
        assert!(
            out.contains(r#"<tr class="wp-empty-row"><td colspan="3">"#),
            "out was {out}"
        );
        assert!(out.contains("Nothing recorded yet."), "out was {out}");
        // The scroll wrapper belongs to the section, not to the fragment.
        assert!(!out.contains("wp-table-wrap"), "out was {out}");
    }

    #[test]
    fn sort_links_are_findable_by_the_client() {
        // Zooming the charts never re-renders these links, so app.js rewrites
        // them in place: `data-sort-link` is how it finds them, and the ids are
        // derived from the table id so a link can never name the wrong table.
        let refs = popular_table(PopularKind::Referrers, &[], &params()).into_string();
        assert_eq!(refs.matches("data-sort-link").count(), 3, "refs was {refs}");
        for id in [
            "sort-refs-table-referrer",
            "sort-refs-table-count",
            "sort-refs-table-uniques",
        ] {
            assert!(refs.contains(&format!(r#"id="{id}""#)), "refs was {refs}");
        }

        let paths = popular_table(PopularKind::Paths, &[], &params()).into_string();
        assert!(
            paths.contains(r#"id="sort-paths-table-path""#),
            "paths was {paths}"
        );
        assert!(
            paths.contains(r##"hx-target="#paths-table""##),
            "paths was {paths}"
        );
    }

    #[test]
    fn active_column_is_announced_to_screenreaders() {
        let out = popular_table(PopularKind::Referrers, &[], &params()).into_string();
        assert_eq!(out.matches("aria-sort").count(), 1, "out was {out}");
        assert!(out.contains(r#"aria-sort="descending""#), "out was {out}");
    }

    #[test]
    fn every_column_shows_its_sort_state() {
        // Default ordering: count descending, the other two columns idle.
        let out = popular_table(PopularKind::Referrers, &[], &params()).into_string();
        assert_eq!(out.matches("wp-sort-icon").count(), 3, "out was {out}");
        assert_eq!(
            out.matches("wp-sort-icon wp-sort-idle").count(),
            2,
            "out was {out}"
        );
        assert!(
            out.contains(r#"Views<svg class="wp-sort-icon" viewBox="0 0 12 12""#),
            "out was {out}"
        );
        assert!(out.contains(SORT_DESC_PATH), "out was {out}");

        // Ascending on the name column moves both the icon and its direction.
        let params = PopularParams {
            refs_sort: Sort {
                key: SortKey::Name,
                dir: SortDir::Asc,
            },
            ..params()
        };
        let out = popular_table(PopularKind::Referrers, &[], &params).into_string();
        assert!(
            out.contains(r#"Referrer<svg class="wp-sort-icon" viewBox="0 0 12 12""#),
            "out was {out}"
        );
        assert!(out.contains(SORT_ASC_PATH), "out was {out}");
        assert_eq!(
            out.matches("wp-sort-icon wp-sort-idle").count(),
            2,
            "out was {out}"
        );
        // The icon duplicates what `aria-sort` already says, so it is hidden
        // from the accessibility tree on every column, active or not.
        assert_eq!(
            out.matches(r#"aria-hidden="true""#).count(),
            3,
            "out was {out}"
        );
    }

    /// GitHub's title for a path is usually the path again, minus the repo
    /// prefix. It earns a second line only when it says something new.
    #[test]
    fn path_title_renders_only_when_it_says_something_new() {
        let rows = vec![
            PopularItem {
                name: "/docs".into(),
                title: Some("Docs page".into()),
                count: 3,
                uniques: 2,
            },
            PopularItem {
                name: "/octo/x/blob/main/README.md".into(),
                title: Some("/blob/main/README.md".into()),
                count: 2,
                uniques: 1,
            },
        ];
        let out = popular_table(PopularKind::Paths, &rows, &params()).into_string();
        assert!(
            out.contains(
                r#"title="/docs">/docs<br><span class="wp-muted wp-small">Docs page</span></td>"#
            ),
            "out was {out}"
        );
        assert!(
            out.contains(r#"title="/octo/x/blob/main/README.md">/blob/main/README.md</td>"#),
            "out was {out}"
        );
    }

    /// Every path on this page starts with the repo it is about; the cell
    /// shows what comes after, with the full path on hover.
    #[test]
    fn paths_show_relative_to_the_repo_with_the_full_path_in_the_title() {
        let rows = vec![
            PopularItem {
                name: "/octo/x".into(),
                title: Some("Overview".into()),
                count: 9,
                uniques: 3,
            },
            PopularItem {
                name: "/Octo/X/releases/tag/v1".into(),
                title: Some("releases/tag/v1".into()),
                count: 5,
                uniques: 2,
            },
            PopularItem {
                name: "/octo/xy/issues".into(),
                title: None,
                count: 1,
                uniques: 1,
            },
        ];
        let out = popular_table(PopularKind::Paths, &rows, &params()).into_string();
        // The root reads "/", and its title adds something.
        assert!(
            out.contains(
                r#"title="/octo/x">/<br><span class="wp-muted wp-small">Overview</span></td>"#
            ),
            "out was {out}"
        );
        // The prefix is matched without regard to case.
        assert!(
            out.contains(r#"title="/Octo/X/releases/tag/v1">/releases/tag/v1</td>"#),
            "out was {out}"
        );
        // A sibling repo whose name merely starts the same keeps its path.
        assert!(
            out.contains(r#"title="/octo/xy/issues">/octo/xy/issues</td>"#),
            "out was {out}"
        );
    }

    #[test]
    fn rows_past_the_first_ten_carry_the_disclosure_hook() {
        let rows: Vec<PopularItem> = (0..12)
            .map(|i| item(&format!("site{i:02}.example"), 100 - i, 1))
            .collect();
        let out = popular_table(PopularKind::Referrers, &rows, &params()).into_string();
        assert!(
            out.starts_with(r#"<table id="refs-table" class="wp-num-table" data-more="10">"#),
            "out was {out}"
        );
        assert_eq!(
            out.matches(r#"<tr class="wp-more-row">"#).count(),
            2,
            "out was {out}"
        );
        // The first marked row is the eleventh.
        assert!(
            at(&out, "site09") < at(&out, "wp-more-row"),
            "out was {out}"
        );
        assert!(
            at(&out, "wp-more-row") < at(&out, "site10"),
            "out was {out}"
        );
        // The toggle ships hidden: with JS off every row shows, and nothing
        // offers to hide them.
        assert!(
            out.contains(concat!(
                r#"<tfoot class="wp-more-foot"><tr><td colspan="3">"#,
                r#"<button type="button" class="secondary outline wp-more-toggle" data-more-toggle "#,
                r#"data-more-show="Show all 12" data-more-hide="Show top 10" aria-expanded="true" hidden>"#,
                "Show all 12</button></td></tr></tfoot>"
            )),
            "out was {out}"
        );

        let ten = popular_table(PopularKind::Referrers, &rows[..10], &params()).into_string();
        assert!(!ten.contains("data-more"), "ten was {ten}");
        assert!(!ten.contains("wp-more"), "ten was {ten}");
    }

    /// Byte order put every capitalised referrer before every lower-case one:
    /// Bing, DuckDuckGo, Google, then chatgpt.com.
    #[test]
    fn name_sort_ignores_case_and_breaks_ties_on_the_raw_name() {
        let mut rows = vec![
            item("Google", 1, 1),
            item("bing", 1, 1),
            item("github.com", 1, 1),
            item("DuckDuckGo", 1, 1),
            item("b", 1, 1),
            item("B", 1, 1),
        ];
        Sort {
            key: SortKey::Name,
            dir: SortDir::Asc,
        }
        .apply(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["B", "b", "bing", "DuckDuckGo", "github.com", "Google"]
        );

        // Equal counts fall back to the same case-blind name order.
        let mut rows = vec![item("Zeta", 5, 1), item("alpha", 5, 1)];
        Sort {
            key: SortKey::Count,
            dir: SortDir::Desc,
        }
        .apply(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["alpha", "Zeta"]);
    }

    #[test]
    fn sort_links_dim_their_table_without_disabling_themselves() {
        // `table.htmx-request tbody` is what the indicator lights up, so the
        // rows being replaced fade while the request runs. A real link cannot
        // carry `disabled`, so nothing here tries to.
        let out = popular_table(PopularKind::Referrers, &[], &params()).into_string();
        assert_eq!(
            out.matches(r#"hx-indicator="closest table""#).count(),
            3,
            "out was {out}"
        );
        assert!(!out.contains("hx-disabled-elt"), "out was {out}");
    }

    /// A row's bar is its count against the largest shown, in 5% steps,
    /// rounded up so any traffic at all shows a sliver.
    #[test]
    fn share_bars_scale_to_the_largest_rendered_row() {
        assert_eq!(share_step(0, 141), 0);
        assert_eq!(share_step(1, 141), 1);
        assert_eq!(share_step(70, 141), 10);
        assert_eq!(share_step(141, 141), 20);
        assert_eq!(share_step(0, 0), 0);

        let rows = vec![item("a", 100, 1), item("b", 50, 1), item("c", 0, 1)];
        let out = popular_table(PopularKind::Referrers, &rows, &params()).into_string();
        assert!(
            out.contains(r#"<td class="wp-bar-cell wp-share-20">a</td>"#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<td class="wp-bar-cell wp-share-10">b</td>"#),
            "out was {out}"
        );
        assert!(
            out.contains(r#"<td class="wp-bar-cell wp-share-0">c</td>"#),
            "out was {out}"
        );

        // A lone row is its own largest.
        let one = popular_table(PopularKind::Paths, &[item("/x", 3, 1)], &params()).into_string();
        assert!(
            one.contains(r#"<td class="wp-bar-cell wp-share-20" title="/x">"#),
            "one was {one}"
        );

        // Sorting by name changes the order, never the scale.
        let mut by_name = rows.clone();
        Sort {
            key: SortKey::Name,
            dir: SortDir::Desc,
        }
        .apply(&mut by_name);
        let out = popular_table(PopularKind::Referrers, &by_name, &params()).into_string();
        assert!(
            out.contains(r#"<td class="wp-bar-cell wp-share-10">b</td>"#),
            "out was {out}"
        );
    }
}
