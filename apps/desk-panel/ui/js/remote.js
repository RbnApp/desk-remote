// Browsing the files of the connected PC and fetching one file or folder into Downloads\\Desk-Remote.

import { S, closeModal, esc, ic, invoke, modalEl, openModal, t } from "./core.js";
import { errText, humanSize, trackItem } from "./transfer.js";

const KEY = "tx-remote";

/** The open browser: which PC, which folder; `seq` drops answers that arrive too late. */
let view = null;

/** The folder above `path`; "" is the list of starting places. */
function parentOf(path) {
  const trimmed = path.replace(/\\+$/, "");
  const at = trimmed.lastIndexOf("\\");
  if (at < 0) return "";
  const parent = trimmed.slice(0, at);
  return parent.endsWith(":") ? `${parent}\\` : parent;
}

const join = (folder, name) => (folder ? `${folder.replace(/\\+$/, "")}\\${name}` : name);

function rowHtml(entry) {
  const full = esc(join(view.path, entry.name));
  const name = entry.is_dir
    ? `<button class="btn sm ghost rname" data-act="rf-open" data-path="${full}">${ic("rows")}<span class="fname">${esc(entry.name)}</span></button>`
    : `<span class="rname"><span class="fname" title="${full}">${esc(entry.name)}</span></span>`;
  return `<li class="frow">${name}<span class="fsize">${entry.is_dir ? "" : humanSize(entry.size)}</span>
    <button class="btn sm" data-act="rf-get" data-path="${full}" data-name="${esc(entry.name)}" data-size="${entry.size}" aria-label="${esc(t("transfer.remote.get_named", { name: entry.name }))}">${t("transfer.remote.get")}</button></li>`;
}

function paint(body) {
  const root = modalEl(KEY);
  if (!root) return;
  root.querySelector("#rfPath").textContent = view.path || t("transfer.remote.places");
  root.querySelector("#rfUp").toggleAttribute("disabled", !view.path);
  root.querySelector("#rfList").innerHTML = body;
}

async function go(path) {
  view.path = path;
  const seq = ++view.seq;
  paint(`<li class="hint" role="status">${t("transfer.remote.loading")}</li>`);
  let body;
  try {
    const listing = await invoke("remote_list", { deviceId: view.pc, path });
    const rows = listing.entries.map(rowHtml).join("") || `<li class="hint">${t("transfer.remote.empty")}</li>`;
    body = listing.truncated ? `${rows}<li class="hint">${t("transfer.remote.truncated")}</li>` : rows;
  } catch (e) {
    body = `<li class="msg warn" role="alert">${ic("alert")}${errText(String(e))}</li>`;
  }
  if (view?.seq === seq) paint(body);
}

function close() {
  view = null;
  closeModal(KEY);
}

export function openRemoteFiles(pcId) {
  const pc = S.pcs.find((p) => p.id === pcId);
  view = { pc: pcId, peer: pc?.name ?? "", path: "", seq: 0 };
  openModal({
    key: KEY,
    icon: "copy",
    wide: true,
    title: t("transfer.remote.title", { name: esc(view.peer) }),
    body: `<div class="inline"><button class="btn sm" id="rfUp" data-act="rf-up">${t("transfer.remote.up")}</button><span class="hint rpath" id="rfPath"></span></div>
      <ul class="flist rlist" id="rfList"></ul><p class="hint" id="rfNote" role="status">${t("transfer.remote.hint")}</p>`,
    buttons: [{ act: "rf-close", id: "rfClose", label: t("transfer.remote.close") }],
    focus: "#rfClose",
    onEscape: close,
  });
  go("");
}

async function fetch(el) {
  const { path, name, size } = el.dataset;
  const peer = view.peer;
  try {
    const id = await invoke("transfer_fetch", { deviceId: view.pc, path });
    trackItem(id, { name, total: Number(size), peer, pc: view.pc, dir: "get" });
    modalEl(KEY)?.querySelector("#rfNote").replaceChildren(t("transfer.remote.started", { name }));
  } catch (e) {
    modalEl(KEY)?.querySelector("#rfNote").replaceChildren(errText(String(e)));
  }
}

export const remoteActions = {
  "rf-up": () => go(parentOf(view.path)),
  "rf-open": (el) => go(el.dataset.path),
  "rf-get": (el) => fetch(el),
  "rf-close": () => close(),
};
