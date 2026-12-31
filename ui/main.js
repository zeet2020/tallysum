const { invoke } = window.__TAURI__.core;
const dialog = window.__TAURI__.dialog;

// Errors in this page go to the log file too. The catch stops a failed log call from logging itself forever.
const logError = (e) => window.__TAURI__.log.error(`${e}\n${e?.stack ?? ""}`).catch(() => {});
addEventListener("error", (e) => logError(e.error ?? e.message));
addEventListener("unhandledrejection", (e) => logError(e.reason));

const size = (n) => {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) { n /= 1000; i++; }
  return `${n.toFixed(i ? 1 : 0)} ${units[i]}`;
};
const count = (n, word) => `${n.toLocaleString()} ${word}${n === 1 ? "" : "s"}`;
const speed = (r) => r.secs < 0.1 ? size(r.bytes) : `${size(r.bytes)} in ${r.secs.toFixed(1)} s (${size(r.bytes / r.secs)}/s)`;
const skipped = (r) => (r.skipped ? ` ${count(r.skipped, "file")} skipped (links or special files).` : "");
// A list from the backend is { total, lines }, where `lines` may be only the first of them.
const mapLines = ({ total, lines }, f) => ({ total, lines: lines.map(f) });
const isCut = ({ total, lines }) => total > lines.length;
const reasons = (errors) => mapLines(errors, ([path, why]) => `${path}  (${why})`);
const beside = (path) => path.replace(/[\\/]+$/, "") || "checksums";
// textContent only: file names come from disk and may contain markup.
const el = (tag, text, cls) => Object.assign(document.createElement(tag), { textContent: text, className: cls ?? "" });

/** One group of result lines. Without a name it is the plain checksum list. */
function group([name, hint, list]) {
  const { total, lines } = list;
  const section = el("section", "", name.toLowerCase() || "listing");
  if (name) {
    const heading = el("h3", `${name} `);
    heading.append(el("span", total.toLocaleString()));
    const header = el("header", "");
    header.append(heading, el("small", isCut(list) ? `${hint}, showing the first ${lines.length.toLocaleString()}` : hint));
    section.append(header);
  }
  const pre = el("pre", lines.map((l) => l.replace(/[\r\n]/g, "␤")).join("\n"));
  pre.tabIndex = 0;
  pre.ariaLabel = name || "Checksums";
  section.append(pre);
  return section;
}

/** A tab: its form, the result below and the save bar at the bottom. `run` does the work. */
function setUpTab(id, run) {
  const panel = document.getElementById(id);
  const hint = panel.querySelector(".hint");
  panel.append(document.getElementById("output").content.cloneNode(true));
  const $ = (selector) => panel.querySelector(selector);
  $(".lists").append(hint);
  const form = $("form");
  const fields = form.elements;
  let saving;

  const tab = {
    fields,
    /** tone: "good", "bad" or "" for neutral. groups: [name, hint, { total, lines }], empty ones are left out. */
    show(tone, title, meta, groups = []) {
      $(".verdict").className = `verdict ${tone}`;
      $(".verdict").replaceChildren(el("h2", title), el("p", meta));
      $(".lists").replaceChildren(...groups.filter(([, , list]) => list.total).map(group));
    },
    /** True if the field has a value, otherwise asks for it. */
    need(field, message) {
      if (field.value) return true;
      $("footer").hidden = true;
      tab.show("", "Nothing selected", message);
      field.focus();
      return false;
    },
    /** Runs a backend command with progress and cancel. Returns null if it failed or was cancelled. */
    async job(command, args) {
      const controls = document.querySelectorAll("form :is(input, button), [role=tab]");
      controls.forEach((c) => (c.disabled = true));
      $(".verdict").replaceChildren();
      $(".lists").replaceChildren();
      $("footer").hidden = true;
      $("progress").removeAttribute("value");
      $(".percent").textContent = "";
      $(".status").textContent = "Listing files…";
      $(".busy").hidden = false;
      $(".cancel").focus();
      let seen, since;
      const timer = setInterval(async () => {
        const now = await invoke("progress");
        const [n, total, bytes, bytesTotal] = now;
        if (String(now) !== seen) [seen, since] = [String(now), Date.now()];
        const quiet = Math.floor((Date.now() - since) / 1000);
        if (!total) return;
        const part = Math.min(1, bytesTotal ? bytes / bytesTotal : n / total);
        $("progress").value = part;
        $(".percent").textContent = `${Math.floor(part * 100)}%`;
        $(".status").textContent = `${n.toLocaleString()} of ${count(total, "file")}, ${size(bytes)} of ${size(bytesTotal)}`
          + (quiet < 10 ? "" : `. No data for ${quiet} s, the disk may be failing. The log names the file.`);
      }, 200);
      try {
        return await invoke(command, { ...args, threads: fields.hdd.checked ? 1 : 0 });
      } catch (e) {
        if (e === "Cancelled") tab.show("", "Cancelled", "The run was stopped before it finished.");
        else tab.show("bad", "Could not finish", String(e));
        return null;
      } finally {
        clearInterval(timer);
        $(".busy").hidden = true;
        controls.forEach((c) => (c.disabled = false));
        $(".primary").focus();
      }
    },
    offerSave(label, command, path) {
      saving = { command, path };
      $(".save").textContent = label;
      $("footer p").textContent = "Not saved yet.";
      $("footer").hidden = false;
    },
  };

  form.onsubmit = (e) => { e.preventDefault(); run(tab); };
  $(".cancel").onclick = () => invoke("cancel");
  $(".save").onclick = async () => {
    const out = await dialog.save({ title: "Save result", defaultPath: saving.path });
    if (!out) return;
    try {
      await invoke(saving.command, { out });
      $("footer p").textContent = `Saved to ${out}`;
    } catch (e) {
      $("footer p").textContent = `Not saved. ${e}`;
    }
  };
  for (const button of panel.querySelectorAll("[data-pick]")) {
    const kind = button.dataset.pick;
    const field = kind === "manifest" ? fields.manifest : fields.target;
    const title = { file: "Choose file", folder: "Choose folder", manifest: "Choose checksum file" }[kind];
    button.onclick = async () => {
      const path = await dialog.open({ title, directory: kind === "folder", defaultPath: field.value || undefined });
      if (path) field.value = path;
    };
  }
}

setUpTab("generate", async (tab) => {
  const { target, algo } = tab.fields;
  if (!tab.need(target, "Choose a file or folder first.")) return;
  const r = await tab.job("hash", { target: target.value, algo: algo.value });
  if (!r) return;
  const unread = r.errors.total;
  const title = count(r.files, "checksum") + (unread ? `, ${count(unread, "file")} could not be read` : "");
  const part = r.files > r.preview.length ? ` Showing the first ${r.preview.length.toLocaleString()}, the saved file has all.` : "";
  tab.show(unread ? "bad" : "good", title, `${r.algo}, ${speed(r)}.${skipped(r)}${part}`, [
    ["Unreadable", "not in the list", reasons(r.errors)],
    ["", "", { total: r.files, lines: r.preview }],
  ]);
  tab.offerSave("Save checksums…", "save_checksums", `${beside(target.value)}.${algo.value === "blake3" ? "b3" : "sha256"}`);
});

setUpTab("validate", async (tab) => {
  const { target, manifest } = tab.fields;
  if (!tab.need(target, "Choose a file or folder first.")) return;
  if (!tab.need(manifest, "Choose the checksum file to compare with.")) return;
  const r = await tab.job("check", { target: target.value, manifest: manifest.value });
  if (!r) return;
  const diffs = r.changed.total + r.missing.total + r.new.total + r.moved.total;
  const title = diffs ? `Validation failed: ${count(diffs, "difference")} found`
    : r.errors.total ? `Validation incomplete: ${count(r.errors.total, "file")} could not be read`
    : `Validation passed: ${r.ok === 1 ? "1 file matches" : `all ${count(r.ok, "file")} match`}`;
  const part = [r.changed, r.missing, r.new, r.moved, r.errors, r.matched].some(isCut) ? " Long lists are cut, the saved report has all." : "";
  tab.show(diffs || r.errors.total ? "bad" : "good", title, `${count(r.ok, "file")} matched. ${r.algo}, ${speed(r)}.${skipped(r)}${part}`, [
    ["Changed", "content differs", r.changed],
    ["Missing", "in the checksum file, not in the folder", r.missing],
    ["New", "not in the checksum file", r.new],
    ["Moved", "same content, different path", mapLines(r.moved, ([a, b]) => `${a}  →  ${b}`)],
    ["Unreadable", "not checked", reasons(r.errors)],
    ["Matched", "same content", mapLines(r.matched, (line) => `✓  ${line}`)],
  ]);
  tab.offerSave("Save report…", "save_report", `${beside(target.value)}-report.txt`);
});

window.__TAURI__.app.getVersion().then((v) => { document.getElementById("version").textContent = `v${v}`; });

const tabs = [...document.querySelectorAll("[role=tab]")];
function select(chosen) {
  for (const t of tabs) {
    t.ariaSelected = String(t === chosen);
    t.tabIndex = t === chosen ? 0 : -1;
    document.getElementById(t.getAttribute("aria-controls")).hidden = t !== chosen;
  }
}
tabs.forEach((t, i) => {
  t.onclick = () => select(t);
  t.onkeydown = (e) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    const other = tabs[(i + 1) % tabs.length];
    select(other);
    other.focus();
  };
});

// The log panel at the bottom. Works during a run too.
const log = document.getElementById("log");
const logText = log.querySelector("pre");
async function showLog(toEnd) {
  const [path, text] = await invoke("read_log").catch((e) => ["", `Could not read the log. ${e}`]);
  // Follow new lines only if the end is in view, and leave the text alone if it is the same, it may be selected.
  toEnd ||= logText.scrollHeight - logText.scrollTop - logText.clientHeight < 30;
  log.querySelector("small").textContent = path;
  if (logText.textContent !== text) logText.textContent = text;
  if (toEnd) logText.scrollTop = logText.scrollHeight;
}
let logTimer;
log.ontoggle = () => {
  clearInterval(logTimer);
  if (!log.open) return;
  log.scrollIntoView({ block: "end" });
  showLog(true);
  logTimer = setInterval(showLog, 1000);
};
log.querySelector("input").onchange = (e) => invoke("log_every_file", { on: e.target.checked });
