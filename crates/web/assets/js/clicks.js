// Two small things a page is expected to do: show a password, and open a
// table row wherever it is clicked. Each hangs off a data attribute, and the
// page works without either.

// [data-reveal] beside a password field shows and hides what is in it.
function reveal(button) {
  const field = button.parentElement.querySelector("input");
  if (!field) {
    return;
  }
  const show = field.type === "password";
  field.type = show ? "text" : "password";
  button.setAttribute("aria-pressed", String(show));
}

document.addEventListener("click", (event) => {
  const target = event.target;
  if (!(target instanceof Element)) {
    return;
  }
  const eye = target.closest("[data-reveal]");
  if (eye) {
    reveal(eye);
    return;
  }
  // [data-row-link]: a click anywhere on the row follows its first link,
  // except on a control of its own or at the end of selecting text.
  const row = target.closest("[data-row-link]");
  if (!row || event.defaultPrevented || target.closest("a, button, input, select, label, summary, form")) {
    return;
  }
  if (!getSelection().isCollapsed) {
    return;
  }
  const link = row.querySelector("a[href]");
  link?.dispatchEvent(
    new MouseEvent("click", { bubbles: true, cancelable: true, ctrlKey: event.ctrlKey, metaKey: event.metaKey, shiftKey: event.shiftKey }),
  );
});

// A password is hidden again before it is sent, so the browser offers to
// save it, and never keeps it as a plain field's history.
document.addEventListener("submit", (event) => {
  event.target.querySelectorAll?.('[data-reveal][aria-pressed="true"]').forEach(reveal);
}, true);
