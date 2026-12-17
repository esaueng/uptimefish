// The theme editor's live preview. As its fields change, the page's theme
// stylesheet (link#theme-pack) is pointed at a preview of the draft, so the
// page shows the colours, fonts and corners before they are saved.
//
// The server previews only a draft that passes the checks, and answers 422
// for one that does not: its colours could hide the messages that say what
// is wrong. Then the page keeps the last preview that passed and says so.

const WAITING =
  "Some values do not pass the checks yet, so the page still previews the last version that did. Save to see what to fix.";

let timer = 0;
// Bumped by every edit and every replaced form, so only the newest
// check may change the page.
let generation = 0;

function themeLink() {
  let link = document.getElementById("theme-pack");
  if (!link) {
    link = document.createElement("link");
    link.id = "theme-pack";
    link.rel = "stylesheet";
    document.head.append(link);
  }
  return link;
}

function say(text) {
  const status = document.getElementById("theme-preview-status");
  if (!status) {
    return;
  }
  if (!text) {
    status.replaceChildren();
    return;
  }
  const notice = document.createElement("p");
  notice.className = "notice warn";
  notice.textContent = text;
  status.replaceChildren(notice);
}

async function preview(form, mine) {
  if (!form.dataset.preview) {
    return;
  }
  const href = `${form.dataset.preview}?${new URLSearchParams(new FormData(form))}`;
  let passes = false;
  try {
    const response = await fetch(href, { credentials: "same-origin" });
    // A login page after an expired session is HTML, not a preview.
    const type = response.headers.get("content-type") || "";
    passes = response.ok && type.startsWith("text/css");
  } catch {
    return;
  }
  if (mine !== generation) {
    return;
  }
  say(passes ? "" : WAITING);
  const link = themeLink();
  if (passes && link.getAttribute("href") !== href) {
    link.setAttribute("href", href);
  }
}

function schedule(form) {
  generation += 1;
  const mine = generation;
  clearTimeout(timer);
  // Colour pickers fire many input events while dragging: wait for a pause.
  timer = setTimeout(() => preview(form, mine), 150);
}

function changed(event) {
  const form = event.target.closest?.("#theme-editor");
  if (form) {
    schedule(form);
  }
}

document.addEventListener("input", changed);
document.addEventListener("change", changed);

// The editor form the page shows. Other swaps settle too, such as the
// aquarium's poll, and must leave the preview alone.
let shownForm = document.getElementById("theme-editor");

// A save that comes back with problems replaces the form, but htmx keeps
// the page's head. Show the stylesheet the server chose for the new page,
// as a full load would: the draft's preview when it passes, otherwise the
// saved theme, or none.
document.addEventListener("htmx:afterSettle", () => {
  const form = document.getElementById("theme-editor");
  if (!form || form === shownForm) {
    return;
  }
  shownForm = form;
  // Drop any check still on its way for the old form.
  generation += 1;
  clearTimeout(timer);
  say("");
  const href = form.dataset.themeCss || "";
  if (href) {
    const link = themeLink();
    if (link.getAttribute("href") !== href) {
      link.setAttribute("href", href);
    }
  } else {
    document.getElementById("theme-pack")?.remove();
  }
});
