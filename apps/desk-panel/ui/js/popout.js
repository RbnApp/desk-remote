// A tab in its own window (second monitor). Rust owns the connection, so moving a tab only changes
// which window draws it; closing that window brings the tab back.

import { S, POPOUT, appWindow, closeModal, esc, invoke, openModal, render, t, toast } from "./core.js";
import { adoptViewer, closeSession, viewerOf, workspace } from "./viewer.js";
import { applyTheme, loadCatalog } from "./theme.js";
import { startTransfer } from "./transfer.js";

/** PCs shown in a separate window: pc id → window label. */
const popped = new Map();

export const isPopped = (pcId) => popped.has(pcId);
export const poppedIds = () => [...popped.keys()];

export async function popOut(pcId) {
  const viewer = viewerOf(pcId);
  const name = viewer?.pc.name ?? S.pcs.find((p) => p.id === pcId)?.name ?? "";
  try {
    popped.set(pcId, await invoke("popout_open", { pcId, title: `${name} — ${t("app.name")}` }));
  } catch {
    toast(t("view.popout_failed"));
    return;
  }
  if (viewer) await closeSession(pcId, { keepLink: true });
}

async function takeBack(label) {
  const pcId = [...popped].find(([, l]) => l === label)?.[0];
  if (!pcId) return;
  popped.delete(pcId);
  const open = await invoke("viewer_sessions").catch(() => []);
  if (!open.some((s) => s.pc_id === pcId)) return; // disconnected over there
  S.pcs = await invoke("list_pcs").catch(() => S.pcs);
  const pc = S.pcs.find((p) => p.id === pcId);
  if (pc) await adoptViewer(pc);
}

function askQuit() {
  openModal({
    key: "quit",
    role: "alertdialog",
    icon: "alert",
    title: esc(t("quit.title")),
    body: `<p>${esc(t("quit.body"))}</p>`,
    focus: '[data-act="quit-stay"]',
    buttons: [
      { act: "quit-stay", label: t("quit.stay") },
      { act: "quit-now", label: t("quit.quit"), cls: "primary" },
    ],
  });
}

/** Main window: hear about closed separate windows and about quitting with a transfer running. */
export async function startPopouts() {
  await appWindow().listen("popout-closed", (e) => takeBack(e.payload));
  await appWindow().listen("quit-asked", () => askQuit());
}

/** Separate window: one viewer for one PC, taking over its running connection. */
export async function bootPopout(startTabs) {
  S.pcs = await invoke("list_pcs");
  const pc = S.pcs.find((p) => p.id === POPOUT);
  if (!pc) {
    await appWindow().close();
    return;
  }
  await startTransfer();
  await startTabs();
  // Theme and language changes made in the main window apply here too.
  await window.__TAURI__.event.listen("settings-changed", async () => {
    S.settings = await invoke("get_settings");
    await Promise.all([loadCatalog(), applyTheme()]);
    render();
  });
  await adoptViewer(pc); // closes this window when there is nothing to take over
}

export const popoutActions = {
  popout: () => popOut(workspace.focus),
  "quit-stay": () => closeModal("quit"),
  "quit-now": () => invoke("app_quit"),
};
