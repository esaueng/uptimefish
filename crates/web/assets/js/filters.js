// The dashboard's toolbar. A filter swaps the whole list, toolbar included,
// so what someone was in the middle of is carried over to the new one:
// letters typed since the request left, the open Filter menu, and the
// keyboard's place in it. (htmx itself gives the focus back to a control
// with the same id, unless that is in a closed menu.)

let kept = null;

document.addEventListener("htmx:beforeSwap", (event) => {
  if (event.detail.target?.id !== "monitors") {
    return;
  }
  const { elt, formData } = event.detail.requestConfig;
  const active = document.activeElement;
  const menu = active?.closest("#monitors details");
  kept = { focus: menu?.querySelector("summary").id };
  if (elt.matches("#filters")) {
    const filter = elt.querySelector("details.filter");
    if (filter.open) {
      kept.filter = { scroll: filter.querySelector(".menu-panel").scrollTop };
      kept.focus = menu === filter ? active.id : undefined;
    }
    if (active?.id === "monitor-search") {
      kept.typed = { text: active.value, start: active.selectionStart, end: active.selectionEnd, sent: formData.get("q") ?? "" };
    }
  }
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id !== "monitors" || !kept) {
    return;
  }
  const { filter, focus, typed } = kept;
  if (filter) {
    const menu = document.querySelector("details.filter");
    menu.classList.add("is-kept");
    menu.open = true;
    menu.querySelector(".menu-panel").scrollTop = filter.scroll;
  }
  if (focus) {
    document.getElementById(focus)?.focus({ preventScroll: true });
  }
  const search = document.getElementById("monitor-search");
  if (typed && search && search.value !== typed.text) {
    search.value = typed.text;
    search.setSelectionRange(typed.start, typed.end);
  }
  say();
});

// Once htmx knows the new form: ask again for what was typed meanwhile.
document.addEventListener("htmx:afterSettle", (event) => {
  if (event.detail.target?.id !== "monitors" || !kept) {
    return;
  }
  const { typed } = kept;
  kept = null;
  if (typed && typed.text.trim() !== typed.sent.trim()) {
    document.getElementById("filters")?.requestSubmit();
  }
});

// Only after a filter, and only when the words change: the refresh every
// 30 seconds has nothing to announce.
function say() {
  const status = document.getElementById("list-status");
  const n = document.querySelectorAll("#monitor-table [data-monitor]").length;
  const words = n === 0 ? "No monitors match" : n === 1 ? "1 monitor listed" : n + " monitors listed";
  if (status && status.textContent !== words) {
    status.textContent = words;
  }
}
