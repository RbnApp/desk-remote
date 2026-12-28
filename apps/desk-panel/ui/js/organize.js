// What the owner adds to the PC list: favorites, tags, notes, the sort order, and workspaces
// (open tabs saved under a name).

import { S, $, closeModal, esc, ic, invoke, openModal, t, toast } from "./core.js";
import { saveSettings } from "./settings.js";
import { openViewer, showPair, workspace } from "./viewer.js";
import { isPopped, poppedIds } from "./popout.js";

const KEY = "workspaces";
const NAME_MAX = 40;

/** The panel's own data about a PC (favorite, tags, note, last_connected). */
export const metaOf = (pcId) => S.settings?.paired_pcs?.find((p) => p.id === pcId) ?? {};

export const reachable = (pc) => pc.status === "online" || pc.status === "warning";

/** Every typed word must be found in the name, a tag or the note. */
export function matches(pc, query) {
  const { tags = [], note } = metaOf(pc.id);
  const text = [pc.name, ...tags, note ?? ""].join("\n").toLocaleLowerCase(S.lang);
  return query.toLocaleLowerCase(S.lang).split(/\s+/).every((word) => text.includes(word));
}

/** Favorites first; inside each group by name, or newest connection first. */
export function sortPcs(pcs) {
  const recent = S.settings.list_sort === "recent";
  const key = (pc) => metaOf(pc.id);
  return [...pcs].sort(
    (a, b) =>
      Number(!!key(b).favorite) - Number(!!key(a).favorite)
      || (recent ? (key(b).last_connected ?? 0) - (key(a).last_connected ?? 0) : 0)
      || a.name.localeCompare(b.name, S.lang),
  );
}

// ---------- workspaces ----------

const saved = () => S.settings.workspaces ?? [];
const openIds = () => [...workspace.order, ...poppedIds()];
const sameName = (a, b) => a.toLocaleLowerCase(S.lang) === b.toLocaleLowerCase(S.lang);
const nameOf = (id) => S.pcs.find((p) => p.id === id)?.name;

function row(set, index) {
  const names = set.pcs.map(nameOf).filter(Boolean).join(", ") || t("ws.none_left");
  return `<li class="ws-row"><div class="ws-text"><b>${esc(set.name)}</b><span class="hint">${esc(names)}</span></div>
    <button class="btn sm primary" data-act="ws-open" data-index="${index}" aria-label="${esc(`${t("ws.open")} — ${set.name}`)}">${t("ws.open")}</button>
    <button class="btn sm icon danger" data-act="ws-delete" data-index="${index}" title="${esc(t("ws.delete"))}" aria-label="${esc(`${t("ws.delete")} — ${set.name}`)}">${ic("x")}</button></li>`;
}

export function openWorkspaces() {
  const list = saved().length ? `<ul class="ws-list">${saved().map(row).join("")}</ul>` : `<p class="hint">${t("ws.empty")}</p>`;
  const form = openIds().length
    ? `<div class="field"><label for="wsName">${t("ws.name")}</label><div class="inline"><input id="wsName" class="input" type="text" maxlength="${NAME_MAX}" autocomplete="off"><button class="btn" data-act="ws-save">${t("ws.save")}</button></div><p class="hint">${t("ws.save_hint")}</p></div>`
    : `<p class="hint">${t("ws.need_tabs")}</p>`;
  openModal({
    key: KEY,
    icon: "layers",
    wide: true,
    title: esc(t("ws.title")),
    body: list + form,
    focus: openIds().length ? "#wsName" : '[data-act="ws-open"]',
    onEnter: () => saveCurrent(),
    buttons: [{ act: "ws-close", label: t("ws.close") }],
  });
}

async function saveCurrent() {
  const name = $("#wsName")?.value.trim();
  if (!name || !openIds().length) {
    $("#wsName")?.focus();
    return;
  }
  const set = { name, pcs: openIds(), pair: workspace.split ? [...workspace.pair] : [] };
  const others = saved().filter((w) => !sameName(w.name, name));
  try {
    await saveSettings({ workspaces: [...others, set] });
    toast(t("ws.saved", { name }));
  } catch {
    toast(t("error.unknown"));
  }
  openWorkspaces();
}

async function remove(index) {
  try {
    await saveSettings({ workspaces: saved().filter((_, i) => i !== index) });
  } catch {
    toast(t("error.unknown"));
  }
  openWorkspaces();
}

/** Opens every PC of a saved set; deleted and unreachable ones are left out and counted. */
export async function openWorkspace(index) {
  const set = saved()[index];
  if (!set) return;
  closeModal(KEY);
  S.pcs = await invoke("list_pcs").catch(() => S.pcs);
  let skipped = 0;
  for (const id of set.pcs) {
    const pc = S.pcs.find((p) => p.id === id);
    if (isPopped(id)) continue;
    if (pc && (reachable(pc) || workspace.order.includes(id))) openViewer(id);
    else skipped += 1;
  }
  showPair(set.pair ?? []);
  if (skipped) toast(t("ws.skipped", { n: skipped }));
}

export const workspaceActions = {
  "ws-open-list": () => openWorkspaces(),
  "ws-open": (el) => openWorkspace(Number(el.dataset.index)),
  "ws-delete": (el) => remove(Number(el.dataset.index)),
  "ws-save": () => saveCurrent(),
  "ws-close": () => closeModal(KEY),
};
