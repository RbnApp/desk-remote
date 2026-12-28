// Ctrl+K: find a PC or an action by typing and run it from the keyboard.
// While a remote screen has control the shortcut belongs to that PC (input.js takes it and marks
// the event handled); the toolbar button opens the palette there.

import { S, $, POPOUT, closeModal, esc, go, ic, invoke, modalEl, openModal, t } from "./core.js";
import { matches, openWorkspace, openWorkspaces, reachable, sortPcs } from "./organize.js";
import { openViewer, sessions, toggleSplit, workspace } from "./viewer.js";
import { popOut } from "./popout.js";
import { transferActions } from "./transfer.js";

const KEY = "palette";
let shown = [];
let cursor = 0;

const has = (text, query) =>
  query.toLocaleLowerCase(S.lang).split(/\s+/).every((word) => text.toLocaleLowerCase(S.lang).includes(word));

function commands(query) {
  const pcs = sortPcs(S.pcs.filter((p) => matches(p, query) && reachable(p)));
  const connect = pcs.map((pc) => ({ icon: "link", label: t("palette.connect", { name: pc.name }), run: () => openViewer(pc.id) }));
  // Sending files is listed once the search narrows things down, or it doubles the whole list.
  const send = query.trim()
    ? pcs.map((pc) => ({ icon: "send", label: t("palette.send", { name: pc.name }), run: () => transferActions["tx-card"]({ dataset: { id: pc.id } }) }))
    : [];
  const actions = [
    ...(S.settings.workspaces ?? []).map((w, i) => ({ icon: "layers", label: t("palette.workspace", { name: w.name }), run: () => openWorkspace(i) })),
    { icon: "layers", label: t("palette.workspaces"), run: () => openWorkspaces() },
    ...(workspace.order.length > 1 ? [{ icon: "rows", label: t("tabs.split"), run: () => toggleSplit() }] : []),
    ...sessions()
      .filter((v) => v.pc.id === workspace.focus && v.phase === "live")
      .map((v) => ({ icon: "popout", label: t("palette.popout", { name: v.pc.name }), run: () => popOut(v.pc.id) })),
    { icon: "grid", label: t("nav.pcs"), run: () => go("list") },
    { icon: "plus", label: t("list.add"), run: () => go("pair") },
    { icon: "monitor", label: t("incoming.nav"), run: () => go("incoming") },
    { icon: "settings", label: t("nav.settings"), run: () => go("settings") },
  ].filter((a) => has(a.label, query));
  return [...connect, ...send, ...actions];
}

function paint() {
  const root = modalEl(KEY);
  if (!root) return;
  const input = root.querySelector("#palQ");
  shown = commands(input.value);
  cursor = Math.max(0, Math.min(cursor, shown.length - 1));
  root.querySelector("#palList").innerHTML = shown
    .map((c, i) => `<li id="pal-${i}" role="option" aria-selected="${i === cursor}" data-act="pal-run" data-index="${i}">${ic(c.icon)}<span>${esc(c.label)}</span></li>`)
    .join("");
  root.querySelector(".pal-none").hidden = shown.length > 0;
  if (shown.length) input.setAttribute("aria-activedescendant", `pal-${cursor}`);
  else input.removeAttribute("aria-activedescendant");
  root.querySelector(`#pal-${cursor}`)?.scrollIntoView({ block: "nearest" });
}

function run(index) {
  const command = shown[index];
  if (!command) return;
  closeModal(KEY);
  command.run();
}

export async function openPalette() {
  cursor = 0;
  openModal({
    key: KEY,
    icon: "search",
    wide: true,
    title: esc(t("palette.title")),
    body: `<label class="sr" for="palQ">${t("palette.title")}</label>
      <input id="palQ" class="input" type="text" role="combobox" aria-expanded="true" aria-controls="palList" autocomplete="off" placeholder="${esc(t("palette.placeholder"))}">
      <ul id="palList" class="pal-list" role="listbox" aria-label="${esc(t("palette.title"))}"></ul>
      <p class="hint pal-none" role="status" hidden>${t("palette.none")}</p>`,
    focus: "#palQ",
    buttons: [{ act: "pal-close", label: t("palette.close") }],
  });
  paint();
  // Statuses may be old when the palette is opened from a viewer.
  const next = await invoke("list_pcs").catch(() => null);
  if (next) S.pcs = next;
  paint();
}

export const paletteActions = {
  palette: () => openPalette(),
  "pal-run": (el) => run(Number(el.dataset.index)),
  "pal-close": () => closeModal(KEY),
};

document.addEventListener("input", (e) => {
  if (e.target.id !== "palQ") return;
  cursor = 0;
  paint();
});

document.addEventListener("keydown", (e) => {
  if (e.target.id === "palQ") {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      cursor = (cursor + (e.key === "ArrowDown" ? 1 : -1) + shown.length) % Math.max(1, shown.length);
      paint();
    } else if (e.key === "Enter") {
      e.preventDefault();
      run(cursor);
      return;
    }
  }
  // `defaultPrevented`: the remote screen already took the keys.
  if (POPOUT || e.code !== "KeyK" || !e.ctrlKey || e.altKey || e.shiftKey || e.defaultPrevented) return;
  e.preventDefault();
  if (modalEl(KEY)) closeModal(KEY);
  else if ($("#modal").hidden && S.settings) openPalette();
});
