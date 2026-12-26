// Copy buttons: <button type="button" data-copy="text"> puts its text on
// the clipboard and says so, or says data-copied="Token copied." instead
// where the text is a secret or long. An http:// dashboard on a private
// network has no clipboard API, so a selected field and the old command
// stand in.

import { toast } from "./toast.js";

function select(text) {
  const field = document.createElement("textarea");
  field.value = text;
  field.className = "visually-hidden";
  field.setAttribute("readonly", "");
  document.body.append(field);
  field.select();
  const copied = document.execCommand("copy");
  field.remove();
  return copied;
}

async function copy(text) {
  if (navigator.clipboard && window.isSecureContext) {
    await navigator.clipboard.writeText(text);
    return true;
  }
  return select(text);
}

document.addEventListener("click", async (event) => {
  const button = event.target.closest("[data-copy]");
  if (!button) {
    return;
  }
  // A path is copied as the whole address, which someone else can open.
  const given = button.dataset.copy;
  const value = given.startsWith("/") ? new URL(given, location.href).href : given;
  const copied = await copy(value).catch(() => false);
  button.focus({ preventScroll: true });
  toast(copied ? button.dataset.copied || "Copied " + value : "Could not copy. Select the text and copy it by hand.", copied ? "good" : "bad");
});
