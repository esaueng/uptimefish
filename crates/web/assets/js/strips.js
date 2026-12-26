// On phones the filter chips and the settings tabs scroll sideways, with no
// scrollbar. When they are drawn, bring the current one into view, or
// nothing would look selected. Not on other refreshes: someone may have
// scrolled the strip since.

const STRIPS = ".chips, .subnav";

function reveal(root) {
  const strips = [...root.querySelectorAll(STRIPS)];
  if (root instanceof Element && root.matches(STRIPS)) {
    strips.push(root);
  }
  strips.forEach((strip) => {
    const current = strip.querySelector('[aria-current]:not([aria-current="false"])');
    if (current && strip.scrollWidth > strip.clientWidth) {
      const outer = strip.getBoundingClientRect();
      const inner = current.getBoundingClientRect();
      strip.scrollLeft += inner.left + inner.width / 2 - (outer.left + outer.width / 2);
    }
  });
}

reveal(document);
document.addEventListener("htmx:load", (event) => reveal(event.detail.elt));

// A browser leaves an item that is partly in view where it is, so the
// keyboard could be on one nobody can read. Clicks do not move the strip.
document.addEventListener("focusin", (event) => {
  const item = event.target;
  const strip = item.closest?.(STRIPS);
  if (strip && strip.scrollWidth > strip.clientWidth && item.matches(":focus-visible")) {
    item.scrollIntoView({ inline: "center", block: "nearest" });
  }
});

// Of a text area, only the caret's line is brought into view, which can
// leave the rest under a bar that sticks to the foot of the window.
document.addEventListener("keyup", (event) => {
  if (event.key === "Tab" && event.target.matches?.("textarea")) {
    event.target.scrollIntoView({ block: "nearest" });
  }
});
