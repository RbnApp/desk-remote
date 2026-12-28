// Entry point: loads state from Rust, wires global events, shows the window.

import { S, $, POPOUT, appWindow, closeModal, go, invoke, refocus, render } from "./core.js";
import { applyTheme, loadCatalog, loadPreviews, watchSystemTheme } from "./theme.js";
import { confirmUnpair, doRename, doUnpair, loadPcs, openRename, refreshResults, toggleFavorite } from "./list.js";
import "./ctxmenu.js";
import { incomingActions, setIncomingEnabled, startIncoming } from "./incoming.js";
import { startTransfer, transferActions } from "./transfer.js";
import { remoteActions } from "./remote.js";
import { onCodeInput, onTargetInput, pair, pickTarget, resetPair, submitPair } from "./pair.js";
import {
  cancelTailscaleConnect,
  connectTailscale,
  onIdleChange,
  disconnectTailscale,
  onSettingChange,
  saveSettings,
  startSidebarPolling,
} from "./settings.js";
import { armHideAll, focusedViewer, openViewer, setControlFrom, toggleFullscreen, viewerActions, workspace } from "./viewer.js";
import { startUpdate, updateActions } from "./update.js";
import { startTabs, tabActions } from "./tabs.js";
import { workspaceActions } from "./organize.js";
import { paletteActions } from "./palette.js";
import { bootPopout, popoutActions, startPopouts } from "./popout.js";

const actions = {
  connect: (el) => openViewer(el.dataset.id),
  clear: () => {
    S.filter = "all";
    S.query = "";
    render();
  },
  retry: () => loadPcs(),
  unpair: (el) => confirmUnpair(el.dataset.id),
  rename: (el) => openRename(el.dataset.id),
  "rename-do": () => doRename(),
  "rename-cancel": () => closeModal("rename"),
  "unpair-do": () => doUnpair(),
  "unpair-cancel": () => closeModal("unpair"),
  fav: (el) => toggleFavorite(el.dataset.id),
  "pick-target": (el) => pickTarget(el.dataset.address),
  "pair-again": () => {
    resetPair();
    render();
  },
  "ts-connect": () => connectTailscale(),
  "ts-cancel": () => cancelTailscaleConnect(),
  "ts-disconnect": () => disconnectTailscale(),
  ...viewerActions,
  ...tabActions,
  ...incomingActions,
  ...transferActions,
  ...remoteActions,
  ...updateActions,
  ...workspaceActions,
  ...paletteActions,
  ...popoutActions,
};

document.addEventListener("click", (e) => {
  const el = e.target.closest("[data-go],[data-act],[data-filter]");
  if (!el) return;
  if (el.dataset.go) {
    if (el.dataset.go === "pair" && pair.phase === "success") resetPair();
    go(el.dataset.go);
  } else if (el.dataset.filter) {
    S.filter = el.dataset.filter;
    render();
  } else {
    actions[el.dataset.act]?.(el);
  }
});

document.addEventListener("change", async (e) => {
  const { name, id, value, checked } = e.target;
  if (id === "listSort") {
    await saveSettings({ list_sort: value });
    render();
    refocus("#listSort");
  } else if (name === "view") {
    await saveSettings({ list_view: value });
    render();
    refocus('input[name="view"]:checked');
  } else if (name === "palette" || name === "mode" || name === "lang") {
    await onSettingChange(name, value);
  } else if (name === "idle") {
    await onIdleChange(value);
  } else if (id === "autoUpdate") {
    await saveSettings({ auto_update: checked });
    render();
    refocus("#autoUpdate");
  } else if (id === "sharedClipboard") {
    await saveSettings({ shared_clipboard: checked });
    render();
    refocus("#sharedClipboard");
  } else if (id === "grabSystemKeys") {
    await saveSettings({ grab_system_keys: checked });
    render();
    refocus("#grabSystemKeys");
  } else if (id === "incEnabled") {
    setIncomingEnabled(checked);
  } else if (e.target.dataset.ctl !== undefined) {
    setControlFrom(e.target);
  }
});

document.addEventListener("input", (e) => {
  const { id, value } = e.target;
  if (id === "q") {
    S.query = value;
    refreshResults();
  } else if (id === "code") {
    onCodeInput(e.target);
  } else if (id === "target") {
    onTargetInput(value);
  } else if (id === "pname") {
    pair.name = value;
  }
});

document.addEventListener("submit", (e) => {
  if (e.target.id !== "pairForm") return;
  e.preventDefault();
  submitPair();
});

document.addEventListener("mousemove", () => {
  if (workspace.fs && S.screen === "viewer") armHideAll();
});

document.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && e.target.id === "renameName") {
    e.preventDefault();
    doRename();
    return;
  }
  if (S.screen !== "viewer") return;
  armHideAll();
  if (e.key === "Escape" && workspace.fs && !focusedViewer()?.control) toggleFullscreen();
});

async function boot() {
  try {
    S.info = await invoke("app_info");
    S.settings = await invoke("get_settings");
    await Promise.all([loadCatalog(), loadPreviews(), applyTheme()]);
    watchSystemTheme();
    if (POPOUT) {
      await bootPopout(startTabs);
      return;
    }
    render();
    loadPcs();
    startSidebarPolling();
    startIncoming();
    startTransfer();
    startTabs();
    startUpdate();
    startPopouts();
  } finally {
    await appWindow().show();
  }
}

boot();
