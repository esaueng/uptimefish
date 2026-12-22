// On phones the filter chips and the settings tabs scroll sideways, with no
// scrollbar. Whenever they are drawn, bring the current one into view, or
// nothing would look selected.

function reveal() {
  document.querySelectorAll(".chips, .subnav").forEach((strip) => {
    const current = strip.querySelector('[aria-current]:not([aria-current="false"])');
    if (current && strip.scrollWidth > strip.clientWidth) {
      const outer = strip.getBoundingClientRect();
      const inner = current.getBoundingClientRect();
      strip.scrollLeft += inner.left + inner.width / 2 - (outer.left + outer.width / 2);
    }
  });
}

reveal();
document.addEventListener("htmx:load", reveal);
