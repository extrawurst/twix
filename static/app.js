// Submit page: check a link as soon as it is pasted or typed, and show the result inline.
(() => {
  "use strict";
  const input = document.querySelector("[data-check-url]");
  if (!input) return;
  const out = document.getElementById("check");
  let last = "";
  let timer;
  let inflight;

  const run = () => {
    const url = input.value.trim();
    if (url === last || !/^https?:\/\/[^\s/]+\.[^\s]+$/i.test(url)) return;
    last = url;
    inflight?.abort();
    inflight = new AbortController();
    out.innerHTML = '<p class="muted checking">Checking…</p>';
    fetch("/community/submit/check?url=" + encodeURIComponent(url), { signal: inflight.signal })
      .then((r) => {
        // An expired session redirects to the login page: reload into it.
        if (r.redirected) return location.reload();
        if (!r.ok) throw new Error(r.status);
        return r.text().then((html) => {
          out.innerHTML = html;
          out.querySelector("[name=title]")?.focus();
        });
      })
      .catch((e) => {
        if (e.name !== "AbortError") out.innerHTML = '<p class="notice error">The check failed. Try again.</p>';
      });
  };

  input.addEventListener("paste", () => setTimeout(run, 0));
  input.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(run, 600);
  });
  input.form.addEventListener("submit", (e) => {
    e.preventDefault();
    last = "";
    run();
  });
})();

// Copy buttons: data-copy holds a selector for the element whose text to copy.
document.querySelectorAll("[data-copy]").forEach((btn) => {
  btn.addEventListener("click", async () => {
    const src = document.querySelector(btn.dataset.copy);
    if (!src) return;
    try {
      await navigator.clipboard.writeText(src.textContent);
    } catch {
      getSelection().selectAllChildren(src);
      document.execCommand("copy");
    }
    const label = btn.textContent;
    btn.textContent = "Copied ✓";
    setTimeout(() => (btn.textContent = label), 1500);
  });
});

// A crafted hash must not throw and stop the handlers below.
function hashTarget(root) {
  try {
    return location.hash && root.querySelector("#" + CSS.escape(decodeURIComponent(location.hash.slice(1))));
  } catch {
    return null;
  }
}

// Remember collapsed draft sections per browser.
document.querySelectorAll("details.group[id]").forEach((d) => {
  const key = "twix-collapsed-" + d.id;
  // A link to an entry inside opens its section.
  if (hashTarget(d)) d.open = true;
  else if (localStorage.getItem(key) === "1") d.open = false;
  d.addEventListener("toggle", () => localStorage.setItem(key, d.open ? "0" : "1"));
});

// Touch has no hover: a tap on a count toggles its details.
document.addEventListener("click", (e) => {
  const tip = e.target.closest(".tip");
  document.querySelectorAll(".tip.show").forEach((t) => t !== tip && t.classList.remove("show"));
  if (tip) tip.classList.toggle("show");
});

// Forms with data-confirm ask before submitting (e.g. deactivating a user).
document.addEventListener("submit", (e) => {
  const msg = e.target.dataset?.confirm;
  if (msg && !confirm(msg)) e.preventDefault();
});

// Collapse/Expand flips the card at once and saves in the background.
document.querySelectorAll("form.collapse").forEach((form) => {
  let saving = Promise.resolve(); // one request at a time, so the last click wins
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    const collapsed = form.closest(".list").classList.toggle("collapsed");
    form.querySelector("button").setAttribute("aria-expanded", !collapsed);
    // Without `back` the server answers 204; anything else (e.g. a sign-in redirect) reloads.
    const body = new URLSearchParams({ collapse: collapsed });
    saving = saving
      .then(() => fetch(form.action, { method: "POST", body, redirect: "manual" }))
      .then((r) => { if (r.status !== 204) throw new Error(r.status); })
      .catch(() => location.reload());
  });
});

// Refresh waits for the server's PR sync, spinning, then reloads.
document.querySelectorAll("form.refresh").forEach((form) => {
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    const button = e.submitter;
    if (!button || button.disabled || button.getAttribute("aria-disabled") === "true") return;
    button.setAttribute("aria-disabled", "true"); // not `disabled`: see the template
    button.classList.add("spinning");
    const body = new URLSearchParams(new FormData(form));
    fetch(form.action, { method: "POST", body, redirect: "manual" }).finally(() => location.reload());
  });
});

// Votes post in the background and reload, which keeps the scroll position.
document.querySelectorAll("form.rate").forEach((form) => {
  form.addEventListener("submit", (e) => {
    if (!e.submitter) return; // very old browsers: let the plain form post
    e.preventDefault();
    const body = new URLSearchParams({ [e.submitter.name]: e.submitter.value });
    // Votes toggle: a second click before the reload would clear the first.
    form.querySelectorAll("button").forEach((b) => (b.disabled = true));
    fetch(form.action, { method: "POST", body, redirect: "manual" }).finally(() => location.reload());
  });
});
