// Response-time charts, drawn by the vendored uPlot (a classic script that
// runs before this module). Each <div class="chart" data-series="URL"> is
// filled from the JSON at URL: {"t": [unix seconds], "avg": [ms],
// "max": [ms]}. Colours come from the stylesheet's custom properties, so
// charts follow the theme and are redrawn when it changes.

const HEIGHT = 220;
// The least time an axis spans: from one moment alone uPlot makes up years.
const HOUR = 3600;

function color(name) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

function ms(value) {
  return value == null ? "" : Math.round(value) + " ms";
}

function options(width, few) {
  // uPlot's default legend time format; options() runs only once uPlot has
  // loaded, see draw().
  const time = uPlot.fmtDate("{YYYY}-{MM}-{DD} {h}:{mm}{aa}");
  const axis = {
    stroke: color("--muted"),
    grid: { stroke: color("--border"), width: 1 },
    ticks: { show: false },
    font: "11px " + color("--font"),
  };
  // Of the times there are: for a single one uPlot offers years.
  const range = (u) => {
    const last = u.data[0][u.data[0].length - 1];
    return [Math.min(u.data[0][0], last - HOUR), last];
  };
  return {
    width,
    height: HEIGHT,
    cursor: { drag: { x: false, y: false }, points: { size: 6 } },
    legend: { live: true },
    scales: { x: { time: true, range }, y: { range: (u, min, max) => [0, Math.max(10, max * 1.15)] } },
    series: [
      // uPlot's own time label. With the cursor off the chart every value is
      // blank, which leaves the legend as the key to the two lines.
      { label: "Time", value: (u, v) => (v == null ? "" : time(new Date(v * 1000))) },
      { label: "Average", stroke: color("--chart-line"), fill: color("--chart-fill"), width: 1.5, value: (u, v) => ms(v), spanGaps: false, points: { show: few, size: 6 } },
      { label: "Slowest", stroke: color("--chart-line-2"), width: 1, dash: [3, 3], value: (u, v) => ms(v), spanGaps: false, points: { show: few, size: 6 } },
    ],
    axes: [axis, Object.assign({}, axis, { size: 56, values: (u, values) => values.map(ms) })],
  };
}

function draw(element) {
  if (element.dataset.drawn || typeof uPlot === "undefined") {
    return;
  }
  element.dataset.drawn = "1";
  fetch(element.dataset.series, { credentials: "same-origin", headers: { Accept: "application/json" } })
    .then((response) => {
      if (!response.ok) {
        throw new Error(String(response.status));
      }
      return response.json();
    })
    .then((data) => {
      element.textContent = "";
      if (!data.t.length) {
        const empty = document.createElement("p");
        empty.className = "chart-fallback meta";
        empty.textContent = "No checks in this period yet.";
        element.appendChild(empty);
        return;
      }
      const series = [data.t, data.avg, data.max];
      let chart = null;
      const render = () => {
        chart?.destroy();
        chart = new uPlot(options(element.clientWidth || 600, data.t.length < 3), series, element);
      };
      render();
      new ResizeObserver(() => chart.setSize({ width: element.clientWidth, height: HEIGHT })).observe(element);
      document.addEventListener("uf:theme", render);
      document.addEventListener("uf:look", render);
    })
    .catch(() => {
      element.textContent = "The chart could not be loaded.";
    });
}

function scan(root) {
  if (root.querySelectorAll) {
    root.querySelectorAll("[data-series]").forEach(draw);
  }
}

scan(document);
document.addEventListener("htmx:load", (event) => scan(event.detail.elt));
