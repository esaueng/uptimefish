// UptimeWorker dashboard: draws response-time charts with uPlot.
//
// Loaded as a static file, because the Content Security Policy allows no
// inline scripts. Each `<div class="chart" data-series="URL">` is filled
// from the JSON at URL: {"t": [unix seconds], "avg": [ms], "max": [ms]}.
// Colours come from the stylesheet's custom properties, so charts follow
// the light or dark theme.
(function () {
  "use strict";

  function color(name) {
    return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  }

  function ms(value) {
    return value == null ? "–" : Math.round(value) + " ms";
  }

  function options(width) {
    var axis = {
      stroke: color("--text-muted"),
      grid: { stroke: color("--border"), width: 1 },
      ticks: { stroke: color("--border"), width: 1 },
    };
    return {
      width: width,
      height: 240,
      cursor: { drag: { x: false, y: false } },
      legend: { live: true },
      scales: { x: { time: true }, y: { range: function (u, min, max) { return [0, Math.max(10, max * 1.1)]; } } },
      series: [
        {},
        { label: "Average", stroke: color("--chart-line"), fill: color("--chart-fill"), width: 2, value: function (u, v) { return ms(v); }, spanGaps: false },
        { label: "Slowest", stroke: color("--chart-line-2"), width: 1, dash: [4, 4], value: function (u, v) { return ms(v); }, spanGaps: false },
      ],
      axes: [
        axis,
        Object.assign({}, axis, { size: 64, values: function (u, values) { return values.map(ms); } }),
      ],
    };
  }

  function draw(element) {
    if (element.dataset.drawn) {
      return;
    }
    element.dataset.drawn = "1";
    fetch(element.dataset.series, { credentials: "same-origin", headers: { Accept: "application/json" } })
      .then(function (response) {
        if (!response.ok) {
          throw new Error(response.status);
        }
        return response.json();
      })
      .then(function (data) {
        element.textContent = "";
        if (!data.t.length) {
          var empty = document.createElement("p");
          empty.className = "chart-fallback meta";
          empty.textContent = "No checks in this period yet.";
          element.appendChild(empty);
          return;
        }
        var series = [data.t, data.avg, data.max];
        var chart = null;
        var render = function () {
          if (chart) {
            chart.destroy();
          }
          chart = new uPlot(options(element.clientWidth || 600), series, element);
        };
        render();
        if (window.ResizeObserver) {
          new ResizeObserver(function () {
            chart.setSize({ width: element.clientWidth, height: 240 });
          }).observe(element);
        }
        if (window.matchMedia) {
          window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", render);
        }
      })
      .catch(function () {
        element.textContent = "The chart could not be loaded.";
      });
  }

  function scan(root) {
    if (typeof uPlot === "undefined" || !root.querySelectorAll) {
      return;
    }
    root.querySelectorAll("[data-series]").forEach(draw);
  }

  document.addEventListener("DOMContentLoaded", function () {
    scan(document);
  });
  document.addEventListener("htmx:load", function (event) {
    scan(event.detail.elt);
  });
})();
