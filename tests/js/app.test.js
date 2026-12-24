// The pure helpers of assets/app.js, under Node's own test runner:
//
//   node --test tests/js/app.test.js
//
// They carry the number rules of ARCHITECTURE.md ("Storage rules", "Reading the
// numbers") on the client side: a null is a gap and never a zero, uniques are
// never summed, a running total takes its last observation, and every date is
// UTC. The Rust tests only check that app.js contains certain names.

"use strict";

// West of Greenwich, where reading a UTC date with a local accessor gives the
// day before. In UTC that slip would pass.
process.env.TZ = "America/Los_Angeles";

const test = require("node:test");
const assert = require("node:assert/strict");

// All that app.js touches while it loads. "loading" keeps `boot` from running.
globalThis.window = { location: { href: "http://localhost/" } };
globalThis.document = { readyState: "loading", addEventListener() {} };

const app = require("../../assets/app.js");

/** `count` consecutive day labels from `first`, as the server sends them. */
function days(first, count) {
  const start = Date.parse(first + "T00:00:00Z");
  return Array.from({ length: count }, (_, i) =>
    new Date(start + i * 86400000).toISOString().slice(0, 10),
  );
}

/** The one-series chart spec `bucketCoverage` reads. */
function specFor(source, mode) {
  return { datasets: [{ source, mode }] };
}

// --- Null is a gap, zero is an observation ---------------------------------

test("agg skips nulls in every mode and keeps an unobserved bucket null", () => {
  for (const mode of ["sum", "max", "last"]) {
    assert.equal(app.agg([null, null], [0, 1], mode), null, mode);
    assert.equal(app.agg([null, 4, null], [0, 1, 2], mode), 4, mode);
    assert.equal(app.agg([], [0], mode), null, mode + ", past the end");
  }
});

test("agg keeps an observed zero apart from a gap", () => {
  for (const mode of ["sum", "max", "last"]) {
    assert.equal(app.agg([null, 0], [0, 1], mode), 0, mode);
  }
  assert.equal(app.agg([5, 0], [0, 1], "last"), 0);
});

test("agg rolls up by the series' own rule, over the given days only", () => {
  const values = [3, 9, 2, 100];
  assert.equal(app.agg(values, [0, 1, 2], "sum"), 14);
  assert.equal(app.agg(values, [0, 1, 2], "max"), 9);
  assert.equal(app.agg(values, [0, 1, 2], "last"), 2);
});

test("countObserved counts a zero and not a null", () => {
  assert.equal(app.countObserved([0, null, 7, undefined], [0, 1, 2, 3]), 2);
});

test("strandedPointRadius marks only points too few to draw a line", () => {
  const radii = (data) =>
    data.map((_, i) =>
      app.strandedPointRadius({ dataset: { data }, dataIndex: i }),
    );
  assert.deepEqual(radii([null, 5, null]), [0, 3, 0]);
  assert.deepEqual(radii([null, 0, 0]), [0, 3, 3]);
  assert.deepEqual(radii([1, 2, 3, null, 4]), [0, 0, 0, 0, 3]);
});

// --- Dates -----------------------------------------------------------------

test("parseUtc and fmtUtc round-trip a day without shifting it", () => {
  assert.equal(app.parseUtc("2026-03-01"), Date.UTC(2026, 2, 1));
  for (const day of ["2026-01-01", "2026-12-31", "2028-02-29"]) {
    assert.equal(app.fmtUtc(app.parseUtc(day)), day);
  }
  assert.ok(Number.isNaN(app.parseUtc("2026-03")));
});

test("isoMonday finds the week's Monday, across a year too", () => {
  assert.equal(app.isoMonday("2026-12-21"), "2026-12-21"); // a Monday
  assert.equal(app.isoMonday("2026-12-27"), "2026-12-21"); // its Sunday
  assert.equal(app.isoMonday("2027-01-01"), "2026-12-28");
});

test("calendarSpan knows month lengths and leaves days alone", () => {
  assert.equal(app.calendarSpan("2026-12-21", "week"), 7);
  assert.equal(app.calendarSpan("2026-02", "month"), 28);
  assert.equal(app.calendarSpan("2028-02", "month"), 29);
  assert.equal(app.calendarSpan("2026-12", "month"), 31);
  assert.equal(app.calendarSpan("2026-12-21", "day"), null);
});

test("shortTick names the day, or the month and year", () => {
  assert.equal(app.shortTick("2026-05-08"), "May 8");
  assert.equal(app.shortTick("2026-05"), "May 2026");
});

// --- Ranges and buckets ----------------------------------------------------

test("getBucketKind widens after 90 and after 365 days", () => {
  const kind = (count) => app.getBucketKind(days("2025-01-01", count));
  assert.equal(kind(1), "day");
  assert.equal(kind(90), "day");
  assert.equal(kind(91), "week");
  assert.equal(kind(365), "week");
  assert.equal(kind(366), "month");
});

test("bucketize puts every day in exactly one bucket, in order", () => {
  // Thursday 31 December to Monday 4 January: two ISO weeks, two months.
  const labels = days("2026-12-31", 5);
  assert.deepEqual(app.bucketize(labels, "week"), [
    { key: "2026-12-28", title: "Week of 2026-12-28", dayIdxs: [0, 1, 2, 3] },
    { key: "2027-01-04", title: "Week of 2027-01-04", dayIdxs: [4] },
  ]);
  assert.deepEqual(app.bucketize(labels, "month"), [
    { key: "2026-12", title: "2026-12", dayIdxs: [0] },
    { key: "2027-01", title: "2027-01", dayIdxs: [1, 2, 3, 4] },
  ]);
});

test("tail takes the last days, or everything for All", () => {
  assert.deepEqual(app.tail([1, 2, 3], 2), [2, 3]);
  assert.deepEqual(app.tail([1, 2, 3], 30), [1, 2, 3]);
  assert.deepEqual(app.tail([1, 2, 3], -1), [1, 2, 3]);
  assert.deepEqual(app.tail(undefined, 7), []);
});

test("normalisePeriod falls back to All for a period nobody offers", () => {
  assert.equal(app.normalisePeriod("30"), 30);
  assert.equal(app.normalisePeriod("-1"), -1);
  for (const value of ["31", "", "abc", null, undefined]) {
    assert.equal(app.normalisePeriod(value), -1, String(value));
  }
});

// --- The whole view --------------------------------------------------------

test("computeView sums counts, peaks uniques and carries totals by week", () => {
  // Fourteen weeks from a Monday, two views a day by one visitor.
  const labels = days("2026-01-05", 98);
  const total = labels.map((_, i) => 100 + i);
  const view = app.computeView(
    {
      labels,
      series: {
        stars: total,
        views_count: labels.map(() => 2),
        views_uniques: labels.map(() => 1),
        clones_count: labels.map(() => 2),
        clones_uniques: labels.map(() => 1),
        downloads_total: total,
        pulls_total: total,
      },
    },
    -1,
  );

  assert.equal(view.kind, "week");
  assert.equal(view.keys.length, 14);
  assert.equal(view.uniquesLabel, "Peak daily unique");
  for (const source of ["views_count", "clones_count"]) {
    assert.equal(view.values[source][0], 14, source);
  }
  for (const source of ["views_uniques", "clones_uniques"]) {
    assert.equal(view.values[source][0], 1, source);
  }
  for (const source of ["stars", "downloads_total", "pulls_total"]) {
    assert.equal(view.values[source][0], 106, source);
    assert.equal(view.values[source][13], 197, source);
  }
});

test("computeView plots a day as it was observed, gaps included", () => {
  const view = app.computeView(
    {
      labels: days("2026-03-01", 3),
      series: { views_count: [0, null, 5], views_uniques: [0, null, 2] },
    },
    -1,
  );
  assert.equal(view.uniquesLabel, "Unique");
  assert.deepEqual(view.values.views_count, [0, null, 5]);
  assert.deepEqual(view.values.views_uniques, [0, null, 2]);
  // A series the page did not ship is unobserved, not zero.
  assert.deepEqual(view.values.stars, [null, null, null]);
});

test("computeView zooms to the tail and opens on the carried level", () => {
  const view = app.computeView(
    { labels: days("2026-03-01", 30), series: { stars: Array(30).fill(42) } },
    7,
  );
  assert.equal(view.from, "2026-03-24");
  assert.equal(view.to, "2026-03-30");
  assert.deepEqual(view.values.stars, Array(7).fill(42));
  assert.equal(view.bucketOf.get("2026-03-24"), 0);
  assert.equal(view.bucketOf.has("2026-03-23"), false);
});

test("computeView tells a period that starts mid-week from a short history", () => {
  const labels = days("2026-01-01", 400);
  const zoomed = app.computeView({ labels, series: {} }, 365);
  // 5 February 2026 is a Thursday, so its week keeps four days.
  assert.equal(zoomed.from, "2026-02-05");
  assert.equal(zoomed.cutTo, 4);

  const whole = app.computeView({ labels: labels.slice(0, 100), series: {} }, -1);
  assert.equal(whole.cutTo, 0);
});

// --- Partly observed buckets -----------------------------------------------

test("bucketCoverage says how much of a week was observed", () => {
  const spec = specFor("views_count", "sum");
  const view = {
    titles: ["Week A", "Week B", "Week C", "Week D"],
    spans: [7, 7, 7, 7],
    cutTo: 0,
    observed: { views_count: [2, 7, 0, 6] },
  };
  const coverage = app.bucketCoverage(spec, view);
  assert.deepEqual(coverage.partial, [true, false, false, true]);
  assert.deepEqual(coverage.titles, [
    "Week A · 2 of 7 days observed",
    "Week B",
    "Week C",
    "Week D · 6 of 7 days observed",
  ]);

  // Days cut off by the period were observed: only a real gap says otherwise.
  const heading = (seen) =>
    app.bucketCoverage(spec, {
      titles: ["Week A"],
      spans: [7],
      cutTo: 4,
      observed: { views_count: [seen] },
    }).titles[0];
  assert.equal(heading(4), "Week A · 4 of 7 days in this period");
  assert.equal(heading(3), "Week A · 4 of 7 days in this period, 3 observed");
});

test("bucketCoverage marks the bucket holding today as unfinished", () => {
  const view = (seen, kind) => ({
    kind,
    titles: ["A", "B"],
    spans: kind === "day" ? [null, null] : [7, 7],
    cutTo: 0,
    observed: { views_count: seen, stars: seen },
  });
  const views = specFor("views_count", "sum");
  assert.deepEqual(app.bucketCoverage(views, view([1, 1], "day")), {
    partial: [false, true],
    titles: ["A", "B · still counting"],
  });
  // Nothing read today yet: its rows already say "not observed".
  assert.deepEqual(app.bucketCoverage(views, view([1, 0], "day")), {
    partial: [false, false],
    titles: ["A", "B"],
  });
  // A running total is whole on any day it has.
  const stars = app.bucketCoverage(specFor("stars", "last"), view([1, 1], "day"));
  assert.deepEqual(stars.partial, [false, false]);
  // On a Sunday, or a month's last day, every day of the bucket is observed.
  for (const [kind, span] of [["week", 7], ["month", 31]]) {
    const whole = { ...view([span, span], kind), spans: [span, span] };
    assert.deepEqual(app.bucketCoverage(views, whole), {
      partial: [false, true],
      titles: ["A", "B · still counting"],
    });
  }
  // Before that, the count of days already says it is unfinished.
  assert.equal(
    app.bucketCoverage(views, view([7, 4], "week")).titles[1],
    "B · 4 of 7 days observed",
  );
});

test("bucketCoverage never calls a running total partial", () => {
  const coverage = app.bucketCoverage(specFor("stars", "last"), {
    titles: ["Week A"],
    spans: [7],
    cutTo: 0,
    observed: { stars: [2] },
  });
  assert.deepEqual(coverage, { partial: [false], titles: ["Week A"] });
});

// --- Axis labels and kind colours ------------------------------------------

// --- The chart in words ----------------------------------------------------

test("describeChart says a count that includes today is still counting", () => {
  const describe = (descriptor, values, count, period) => {
    let label = "";
    const canvas = { setAttribute: (_name, text) => (label = text) };
    const { source } = descriptor;
    const payload = {
      labels: days("2026-03-01", count),
      series: { [source]: values },
    };
    const spec = { datasets: [descriptor] };
    app.describeChart(canvas, spec, app.computeView(payload, period));
    return label;
  };
  const views = { source: "views_count", label: "Views", mode: "sum" };
  assert.equal(
    describe(views, [8, 9, 4], 3, 7),
    "Views by day, Mar 1, 2026 to Mar 3, 2026. " +
      "Views: first 8, last 4 (today, still counting), highest 9 on Mar 2, 2026.",
  );
  // Wider buckets, whose last one holds today too.
  const ones = (n) => Array(n).fill(1);
  assert.match(describe(views, ones(99), 99, -1), /last \d+ \(this week, still/);
  assert.match(describe(views, ones(400), 400, -1), /last \d+ \(this month, still/);
  // Nothing read today: the last value is a finished day's.
  assert.match(describe(views, [8, 9, null], 3, 7), /last 9, highest/);
  // A running total is not a count of today.
  const stars = { source: "stars", label: "Stars", mode: "last" };
  assert.match(describe(stars, [8, 9, 9], 3, 7), /last 9, highest/);
});

test("compactTick never prints one label on two gridlines", () => {
  const axis = (from, step) => {
    const ticks = Array.from({ length: 5 }, (_, i) => ({
      value: from + i * step,
    }));
    return ticks.map((tick, i) => app.compactTick(tick.value, i, ticks));
  };
  assert.deepEqual(axis(0, 5000), ["0", "5K", "10K", "15K", "20K"]);
  assert.deepEqual(axis(0, 250), ["0", "250", "500", "750", "1,000"]);
  for (const [from, step] of [
    [52376, 2],
    [52000, 50],
    [1000000, 10000],
  ]) {
    assert.equal(new Set(axis(from, step)).size, 5, `${from} by ${step}`);
  }
});

test("kindSlot agrees with kind_class in src/routes/html/mod.rs", () => {
  // The two values that file's own test pins.
  assert.equal(app.kindSlot("reddit"), 7);
  assert.equal(app.kindSlot("youtube"), 6);
  // Hashed over UTF-8 bytes, like Rust's `.bytes()`, not UTF-16 code units.
  assert.equal(app.kindSlot("café"), 3);
  // Slot 0 is the series accent.
  for (const kind of ["", "hn", "twitter", "launch", "very long kind name ☃"]) {
    const slot = app.kindSlot(kind);
    assert.ok(slot >= 1 && slot <= 7, `${kind} -> ${slot}`);
  }
});

// --- Markers ---------------------------------------------------------------

test("the marker lane answers for the nearest column, however close the dots", () => {
  // Columns 4px apart, half of what the pointer can reach.
  const labels = days("2026-08-01", 3);
  const events = labels.map((date, i) => ({ id: i, date, kind: "release", release: true }));
  const chart = {
    chartArea: { top: 100 },
    scales: { x: { getPixelForValue: (i) => i * 4, getValueForPixel: (x) => x / 4 } },
    $wp: { events, bucketOf: new Map(labels.map((date, i) => [date, i])) },
  };
  const ids = (x, y) => app.hitsAt(chart, x, y).map((ev) => ev.id);

  assert.deepEqual(ids(1, 95), [0]);
  assert.deepEqual(ids(5, 95), [1]);
  assert.deepEqual(ids(16, 95), [2]);
  assert.deepEqual(ids(17, 95), []);
  // The plot below the lane belongs to the data.
  assert.deepEqual(ids(4, 100), []);
});
