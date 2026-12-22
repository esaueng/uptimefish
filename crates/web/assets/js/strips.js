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
