// Response-time charts, drawn by the vendored uPlot (a classic script that
// runs before this module). Each <div class="chart" data-series="URL"> is
// filled from the JSON at URL: {"t": [unix seconds], "avg": [ms],
// "max": [ms]}. Colours come from the stylesheet's custom properties, so
// charts follow the theme and are redrawn when it changes.
//
// The links beside a chart (data-range, the URL of another period's JSON)
// change the period in place: the page stays where it is and the old line
// stays until the new one is there. The page's refresh, asked for with that
// period, brings the figures that depend on it. Without this script, or when
// the line cannot be fetched, they are links to the same page with that
// period.

const HEIGHT = 240;
const DAY = 86400;
// The least time an axis spans: from one moment alone uPlot makes up years.
const HOUR = 3600;

/** Each chart on the page, with what it is showing. */
const charts = new Map();

function color(name) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

/** "127 ms", or "1.5 s" from a second up. */
function ms(value) {
  if (value == null) {
    return "";
  }
  return value < 1000 ? Math.round(value) + " ms" : Number((value / 1000).toFixed(2)) + " s";
}

const pad = (n) => String(n).padStart(2, "0");

const days = new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short" });

function clock(date) {
  return pad(date.getHours()) + ":" + pad(date.getMinutes());
}

// Along the bottom: the time, with the date under the first of each day, or
// dates alone once the marks are a day apart.
function dates(u, splits, axis, space, step) {
  let last = "";
  return splits.map((split) => {
    const date = new Date(split * 1000);
    const day = days.format(date);
    if (step >= DAY) {
      return day;
    }
    const words = day === last ? clock(date) : clock(date) + "\n" + day;
    last = day;
    return words;
  });
}

// Of the times there are: for a single one uPlot offers years.
function span(u) {
  const last = u.data[0][u.data[0].length - 1];
  return [Math.min(u.data[0][0], last - HOUR), last];
}

function options(width, few) {
  const axis = {
    stroke: color("--muted"),
    grid: { stroke: color("--border"), width: 1 },
    ticks: { show: false },
    font: "13px " + color("--ui"),
  };
  const line = (label, stroke, more) =>
    Object.assign({ label, stroke: color(stroke), value: (u, v) => ms(v), spanGaps: false, points: { show: few, size: 7 } }, more);
  return {
    width,
    height: HEIGHT,
    cursor: { drag: { x: false, y: false }, y: false, points: { size: 8 } },
    legend: { live: true, markers: { width: 2, dash: (u, i) => (i === 2 ? "dashed" : "solid") } },
    scales: { x: { time: true, range: span }, y: { range: (u, min, max) => [0, Math.max(10, max * 1.15)] } },
    series: [
      // With the pointer off the chart every value is blank, which leaves
      // the legend as the key to the two lines.
      { label: "Time", value: (u, v) => (v == null ? "" : days.format(new Date(v * 1000)) + ", " + clock(new Date(v * 1000))) },
      line("Average", "--chart-line", { fill: color("--chart-fill"), width: 2 }),
      line("Slowest", "--chart-line-2", { width: 1.5, dash: [4, 4] }),
    ],
    axes: [
      Object.assign({}, axis, {
        // Room for the date's line only when there is one.
        size: (u, values) => (values?.some((words) => words.includes("\n")) ? 52 : 34),
        gap: 9,
        space: 64,
        values: dates,
      }),
      Object.assign({}, axis, { size: 62, space: 44, values: (u, values) => values.map(ms) }),
    ],
  };
}

function note(element, words) {
  const p = document.createElement("p");
  p.className = "chart-fallback meta";
  p.textContent = words;
  element.replaceChildren(p);
}

function render(element) {
  const chart = charts.get(element);
  chart.plot?.destroy();
  chart.plot = null;
  const { t, avg, max } = chart.data;
  // The figures in words, for people who do not see the line.
  const known = avg.filter((value) => value != null);
  if (!known.length) {
    element.setAttribute("aria-label", chart.label);
    note(element, "No response times in this period yet.");
    return;
  }
  const usual = known.reduce((sum, value) => sum + value, 0) / known.length;
  const slowest = Math.max(...max.filter((value) => value != null));
  element.setAttribute("aria-label", chart.label + ": " + ms(usual) + " on average, " + ms(slowest) + " at the slowest");
  element.replaceChildren();
  chart.plot = new uPlot(options(element.clientWidth || 600, t.length < 3), [t, avg, max], element);
}

async function series(url) {
  const response = await fetch(url, { credentials: "same-origin", headers: { Accept: "application/json" } });
  if (!response.ok) {
    throw new Error(String(response.status));
  }
  return response.json();
}

const sizes = new ResizeObserver((entries) => {
  entries.forEach(({ target }) => {
    const plot = charts.get(target)?.plot;
    if (plot && target.clientWidth && plot.width !== target.clientWidth) {
      plot.setSize({ width: target.clientWidth, height: HEIGHT });
    }
  });
});

async function draw(element) {
  if (charts.has(element) || typeof uPlot === "undefined") {
    return;
  }
  // Forget the charts of pages left behind.
  charts.forEach((chart, old) => {
    if (!old.isConnected) {
      sizes.unobserve(old);
      charts.delete(old);
    }
  });
  const chart = { label: element.getAttribute("aria-label"), data: null, plot: null, wanted: element.dataset.series };
  charts.set(element, chart);
  try {
    const data = await series(chart.wanted);
    if (chart.data) {
      return;
    }
    chart.data = data;
    render(element);
    sizes.observe(element);
  } catch {
    note(element, "The chart could not be loaded.");
  }
}

// The rest of the page as it is at `href`: the response figure, the links
// that keep the period, and the address of the page's own refresh. Sent as
// #monitor-head's, whose attributes say what to swap and which request gives
// way.
function refreshPage(href) {
  const url = new URL(href);
  const head = document.getElementById("monitor-head");
  if (head && typeof htmx !== "undefined") {
    htmx.trigger(head, "htmx:abort");
    htmx.ajax("GET", url.pathname + "/live" + url.search, { source: head, target: head });
  }
}

async function changeRange(link) {
  const card = link.closest("section");
  const element = card.querySelector("[data-series]");
  const chart = charts.get(element);
  const url = link.dataset.range;
  chart.wanted = url;
  element.classList.add("is-loading");
  try {
    const data = await series(url);
    // Another period was asked for meanwhile.
    if (chart.wanted !== url) {
      return;
    }
    const words = link.textContent.trim();
    chart.data = data;
    chart.label = chart.label.replace(/last .*$/, "last " + words);
    render(element);
    sizes.observe(element);
    card.querySelector("[data-chart-range]").textContent = "last " + words;
    // The link may have been replaced meanwhile, by one that keeps what
    // else has changed.
    let href = link.href;
    card.querySelectorAll("[data-range]").forEach((other) => {
      if (other.dataset.range === url) {
        other.setAttribute("aria-current", "true");
        href = other.href;
      } else {
        other.removeAttribute("aria-current");
      }
    });
    if (location.href !== href) {
      // htmx loads a page again on Back only where the entry is marked as
      // its own.
      history.replaceState({ htmx: true }, "", location.href);
      history.pushState({ htmx: true }, "", href);
    }
    refreshPage(href);
  } catch {
    location.assign(link.href);
    return;
  }
  element.classList.remove("is-loading");
}

document.addEventListener("click", (event) => {
  const link = event.target instanceof Element ? event.target.closest("a[data-range]") : null;
  if (!link || event.button || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) {
    return;
  }
  if (!charts.get(link.closest("section").querySelector("[data-series]"))?.data) {
    return;
  }
  event.preventDefault();
  changeRange(link);
});

document.addEventListener("uf:theme", () => {
  charts.forEach((chart, element) => {
    if (chart.data && element.isConnected) {
      render(element);
    }
  });
});

function scan(root) {
  root.querySelectorAll?.("[data-series]").forEach(draw);
}

scan(document);
document.addEventListener("htmx:load", (event) => scan(event.detail.elt));
