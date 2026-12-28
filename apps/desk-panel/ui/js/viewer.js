// Live viewers: one Viewer per connected PC (tab) with its own pane, toolbar, overlays and
// reconnection. The tab strip and the drag-and-drop live in tabs.js and drive this module through
// `workspace`, `layout()`, `openViewer()` and `hooks`.

import { S, $, POPOUT, appWindow, esc, go, ic, invoke, mountApp, newChannel, screens, t, toast } from "./core.js";
import { Badge } from "./components.js";
import { VideoPipeline, parseFrame } from "./decoder.js";
import { RemoteCursor } from "./cursor.js";
import { attachInput } from "./input.js";
import { loadPcs } from "./list.js";
import { Outage, RETRY_WINDOW_MIN } from "./reconnect.js";
import { openRemoteFiles } from "./remote.js";
import { isPopped, popOut } from "./popout.js";

/** While lost: how often the countdown repaints and the PC list is asked about this PC. */
const LOST_TICK_MS = 1000;
const HIDE_DELAY_MS = 3000;
const IDLE_POLL_MS = 1000;
const LATENCY_GOOD_MS = 80;
const LATENCY_FAIR_MS = 200;
/** Also leaves the key grab; the same chord is handled here when the grab is off. */
const EXIT_CHORD = "Ctrl+Alt+Enter";
/** "Send keys" menu: chords are ordinary key presses, `system` entries need the PC's service. */
const SPECIAL_KEYS = [
  { id: "cad", label: "Ctrl+Alt+Del", system: "SecureAttention" },
  { id: "win", label: "Win", codes: ["MetaLeft"] },
  { id: "alttab", label: "Alt+Tab", codes: ["AltLeft", "Tab"] },
  { id: "taskmgr", label: "Ctrl+Shift+Esc", codes: ["ControlLeft", "ShiftLeft", "Escape"] },
  { id: "lock", label: "Win+L", system: "Lock" },
];

/** What the window shows: open tabs in order, the active one, and the optional two-up pair. */
export const workspace = { order: [], active: null, split: false, pair: [], focus: null, fs: false };

/** tabs.js hooks in here to repaint the strip when a session changes state. */
export const hooks = { change() {}, close: (pcId) => closeSession(pcId) };

const viewers = new Map();
let nextUid = 1;

export const viewerOf = (pcId) => viewers.get(pcId);
export const focusedViewer = () => viewers.get(workspace.focus) ?? null;
export const paneViewer = (el) => viewers.get(el.closest(".vpane")?.dataset.pc);
export const sessions = () => workspace.order.map((id) => viewers.get(id));
export const visibleIds = () => (S.screen !== "viewer" ? [] : workspace.split ? workspace.pair : [workspace.active]);

const latencyClass = (ms) => (ms < LATENCY_GOOD_MS ? "good" : ms < LATENCY_FAIR_MS ? "mid" : "bad");

function overlayCard(kind, icon, title, body, buttons) {
  const role = kind === "load" ? "status" : "alert";
  return `<div class="overlay" role="${role}"><div class="ov-card"><div class="ico ${kind}">${icon}</div><h2>${title}</h2><p class="hint">${body}</p>${buttons ? `<div class="row">${buttons}</div>` : ""}</div></div>`;
}

/** One live connection to one PC: its own pane, canvas, decoder, channel and input binding. */
class Viewer {
  constructor(pc) {
    this.pc = pc;
    this.uid = nextUid++;
    this.phase = "connecting"; // connecting | live | lost | failed | ended | idle | unsupported
    this.control = false;
    this.hostViewOnly = false;
    this.screenUnavailable = false;
    this.active = true;
    this.fps = 0;
    this.rtt = 0;
    this.decodeMs = 0;
    this.hardware = null;
    // Set from the drop until the picture is back.
    this.outage = null;
    this.dialing = false;
    this.nextAt = 0;
    this.seenOnline = true;
    this.reason = "";
    this.token = 0;
    this.pipeline = null;
    this.retryTimer = 0;
    this.lostTimer = 0;
    this.hideTimer = 0;
    this.chain = Promise.resolve();
    this.idleWarned = false;
    this.clipboardOn = false;
    // The PC's screens and what its agent understands; both arrive after each connect.
    this.screens = [];
    this.activeScreen = "";
    this.systemKeys = false;
    this.el = this.buildPane();
    this.canvas = this.el.querySelector("canvas");
    this.cursor = new RemoteCursor(this.el.querySelector(".screen"), this.canvas);
    // Panes resize with tabs, two-up and fullscreen, not only with the window.
    this.resizeObserver = new ResizeObserver(() => this.cursor.place());
    this.resizeObserver.observe(this.canvas);
    this.releaseKeys = attachInput(
      this.canvas,
      (event) => invoke("viewer_input", { pcId: this.pc.id, event }).catch(() => {}),
      () => this.control && !this.hostViewOnly && this.phase === "live" && workspace.focus === this.pc.id,
    );
    this.paint();
    // Idle auto-close: Rust owns the count (last input per session); this only asks and reacts.
    this.idleTimer = setInterval(() => this.checkIdle(), IDLE_POLL_MS);
  }

  buildPane() {
    const el = document.createElement("section");
    el.className = "vpane";
    el.dataset.pc = this.pc.id;
    el.setAttribute("aria-label", this.pc.name);
    el.innerHTML = `<div class="vbar" role="toolbar" aria-label="${esc(this.pc.name)}"></div>
      <div class="stage"><div class="screen viewonly"><canvas tabindex="0" width="1280" height="720" aria-label="${esc(this.pc.name)}"></canvas></div><div class="overlay-host"></div><div class="idle-banner" hidden></div></div>`;
    // Capture phase: the pane becomes the focused side before the canvas handles the click.
    el.addEventListener("pointerdown", () => setFocus(this.pc.id), true);
    el.addEventListener("change", (e) => {
      if (e.target.dataset.pick === "screen") this.selectScreen(e.target.value);
      else if (e.target.dataset.pick === "keys") this.sendSpecial(e.target.value);
    });
    // Ahead of the remote input binding, so the chord is never sent to the watched PC.
    el.addEventListener("keydown", (e) => {
      if (!workspace.fs || e.code !== "Enter" || !e.ctrlKey || !e.altKey) return;
      e.preventDefault();
      e.stopPropagation();
      this.releaseKeys();
      toggleFullscreen();
    }, true);
    return el;
  }

  /** Copied text is shared with one PC only: the focused tab, on screen, with control on. */
  syncClipboard() {
    const on = !!S.settings.shared_clipboard && this.active && this.control && !this.hostViewOnly
      && this.phase === "live" && workspace.focus === this.pc.id;
    if (on === this.clipboardOn) return;
    this.clipboardOn = on;
    invoke("viewer_set_clipboard", { pcId: this.pc.id, on }).catch(() => {});
  }

  get canSendKeys() {
    return this.control && !this.hostViewOnly && this.phase === "live" && !this.screenUnavailable;
  }

  selectScreen(id) {
    this.releaseKeys();
    this.activeScreen = id;
    invoke("viewer_select_monitor", { pcId: this.pc.id, id }).catch(() => {});
    this.canvas.focus({ preventScroll: true });
  }

  async sendSpecial(id) {
    const key = SPECIAL_KEYS.find((k) => k.id === id);
    this.paint(); // the menu goes back to its title
    this.canvas.focus({ preventScroll: true });
    if (!key || !this.canSendKeys) return;
    const send = (command, args) => invoke(command, { pcId: this.pc.id, ...args }).catch(() => {});
    if (key.system) {
      await send("viewer_system_action", { action: key.system });
      return;
    }
    for (const code of key.codes) await send("viewer_input", { event: { kind: "key", code, pressed: true } });
    for (const code of [...key.codes].reverse()) await send("viewer_input", { event: { kind: "key", code, pressed: false } });
  }

  screenPicker() {
    if (this.screens.length < 2) return "";
    const options = this.screens.map((s, i) => {
      const label = `${i + 1} · ${s.width}×${s.height}${s.primary ? ` (${t("view.screens.main")})` : ""}`;
      return `<option value="${esc(s.id)}" ${s.id === this.activeScreen ? "selected" : ""}>${esc(label)}</option>`;
    });
    return `<select class="pick" data-pick="screen" aria-label="${t("view.screens.label")}" title="${t("view.screens.label")}">${options.join("")}</select>`;
  }

  keyMenu() {
    if (!this.canSendKeys) return "";
    const options = SPECIAL_KEYS.filter((k) => this.systemKeys || !k.system)
      .map((k) => `<option value="${k.id}">${k.label}</option>`);
    return `<select class="pick" data-pick="keys" aria-label="${t("view.keys.label")}"><option value="" selected disabled hidden>${t("view.keys.label")}</option>${options.join("")}</select>`;
  }

  get latencyMs() {
    return Math.round(this.rtt + this.decodeMs);
  }

  /** Dot state shown on the tab. */
  get tabState() {
    if (this.screenUnavailable) return "lost";
    if (this.phase === "live") return "online";
    return this.phase === "connecting" ? "connecting" : "lost";
  }

  toolbar() {
    const live = this.phase === "live" && !this.screenUnavailable;
    const badge = Badge(this.screenUnavailable ? "warning" : live ? "online" : this.phase === "connecting" ? "connecting" : "offline");
    const ms = this.latencyMs;
    const cls = latencyClass(ms);
    const note = `hostNote-${this.uid}`;
    const fsLabel = workspace.fs ? t("view.exit_fullscreen") : t("view.fullscreen");
    const iconBtn = (act, icon, label) => `<button class="btn sm icon" data-act="${act}" title="${esc(label)}" aria-label="${esc(label)}">${ic(icon)}</button>`;
    // The separate window has one PC only, so it offers neither.
    const tools = POPOUT ? "" : `${iconBtn("palette", "search", t("palette.open"))}${live ? iconBtn("popout", "popout", t("view.popout")) : ""}`;
    const liveParts = live
      ? `<span class="stat ${cls}" data-stat="lat"><span>${t("view.latency")}</span><b>${ms}</b>ms<span class="sr">${t(`view.lat.${cls}`)}</span></span>
       <span class="stat" data-stat="fps"><b>${this.fps}</b>fps</span>
       <span class="dec">${this.hardware ? t("view.decoder.hw") : t("view.decoder.sw")}</span><span class="sep"></span>
       ${this.hostViewOnly ? `<span class="pill host" id="${note}">${ic("alert")}<span>${t("view.hostviewonly.pill")}</span></span>` : ""}<label class="sw ${this.hostViewOnly ? "locked" : ""}" title="${esc(this.hostViewOnly ? t("view.hostviewonly.tip", { name: this.pc.name }) : this.control ? t("view.mode.control_hint") : t("view.mode.view_hint"))}"><input type="checkbox" data-ctl ${this.control ? "checked" : ""} ${this.hostViewOnly ? `aria-disabled="true" aria-describedby="${note}"` : ""} role="switch"><span class="tr"></span><span class="pill ${this.control ? "ctl" : ""}">${ic(this.control ? "pointer" : "eye")}<span>${this.control ? t("view.mode.control") : t("view.mode.view")}</span></span><span class="sr">${t("view.control.toggle")}</span></label>
       ${this.screenPicker()}${this.keyMenu()}${workspace.fs && this.canSendKeys ? `<span class="exit-hint">${t("view.keys.exit_hint", { keys: EXIT_CHORD })}</span>` : ""}`
      : "";
    const demo = S.info.demo
      ? `<button class="btn sm" data-act="demo-drop">${ic("wifi-off")}<span class="opt">${t("view.demo.drop")}</span></button><button class="btn sm" data-act="demo-toggle-screen">${ic("alert")}<span class="opt">Ekran</span></button>`
      : "";
    return `<button class="btn sm" data-act="disconnect">${ic("power")}<span class="opt">${t("view.disconnect")}</span><span class="sr">${t("view.disconnect")}</span></button>
    <span class="sep"></span><span class="vname" title="${esc(this.pc.name)}">${esc(this.pc.name)}</span>${badge}<span class="spacer"></span>
    ${liveParts}${demo}
    ${live && this.control && !this.hostViewOnly ? `<button class="btn sm" data-act="v-files" title="${esc(t("transfer.remote.button_hint"))}">${ic("copy")}<span class="opt">${t("transfer.remote.button")}</span><span class="sr">${t("transfer.remote.button")}</span></button>` : ""}
    ${tools}<button class="btn sm icon" data-act="fs" aria-label="${fsLabel}" title="${fsLabel}">${ic(workspace.fs ? "shrink" : "expand")}</button>`;
  }

  overlay() {
    const name = esc(this.pc.name);
    const back = `<button class="btn" data-act="disconnect">${t("tabs.close_session")}</button>`;
    const retry = `<button class="btn primary" data-act="v-retry">${ic("refresh")}${t("view.lost.retry")}</button>`;
    if (this.screenUnavailable) {
      return overlayCard("bad", ic("alert"), t("view.screen_unavailable.title"), t("view.screen_unavailable.body", { name }), back);
    }
    switch (this.phase) {
      case "connecting":
        return overlayCard("load", ic("arc", "spin"), t("view.connecting.title", { name }), t("view.connecting.body"), "");
      case "lost":
        return overlayCard("bad", ic("wifi-off"), t("view.lost.title"), `${t("view.lost.body", { name })}<br><span data-next>${this.nextText()}</span>`, `${retry}<button class="btn" data-act="disconnect">${t("view.lost.give_up")}</button>`);
      case "ended":
        return overlayCard("bad", ic("power"), t("view.ended.title", { name }), t("view.ended.body"), back);
      case "idle":
        return overlayCard("bad", ic("clock"), t("view.idle.title"), t("view.idle.body", { name }), `<button class="btn primary" data-act="v-retry">${ic("refresh")}${t("view.idle.reconnect")}</button>${back}`);
      case "failed":
        if (this.reason === "denied") return overlayCard("bad", ic("x"), t("view.denied.title", { name }), t("view.denied.body"), retry + back);
        if (this.reason === "no_answer") return overlayCard("bad", ic("clock"), t("view.noanswer.title", { name }), t("view.noanswer.body"), retry + back);
        if (this.reason === "unpaired") return overlayCard("bad", ic("alert"), t("view.lost.unpaired_title"), t("view.lost.unpaired_body", { name }), back);
        return overlayCard("bad", ic("alert"), t("view.lost.fail_title"), t("view.lost.fail_body", { name, min: RETRY_WINDOW_MIN }), retry + back);
      case "unsupported":
        return overlayCard("bad", ic("alert"), t("view.unsupported.title"), t("view.unsupported.body"), back);
      default:
        return "";
    }
  }

  paint() {
    this.el.querySelector(".vbar").innerHTML = this.toolbar();
    this.el.querySelector(".overlay-host").innerHTML = this.overlay();
    this.el.querySelector(".screen").className = `screen ${this.control ? "control" : "viewonly"}`;
    this.armHide();
    this.syncClipboard();
    syncGrab();
    hooks.change();
  }

  paintStats() {
    if (this.phase !== "live") return;
    const ms = this.latencyMs;
    const cls = latencyClass(ms);
    const lat = this.el.querySelector('[data-stat="lat"]');
    if (lat) {
      lat.className = `stat ${cls}`;
      lat.innerHTML = `<span>${t("view.latency")}</span><b>${ms}</b>ms<span class="sr">${t(`view.lat.${cls}`)}</span>`;
    }
    const fps = this.el.querySelector('[data-stat="fps"]');
    if (fps) fps.innerHTML = `<b>${this.fps}</b>fps`;
  }

  /** Shows the toolbar again on activity and hides it after a pause in fullscreen. */
  armHide() {
    const bar = this.el.querySelector(".vbar");
    bar.classList.remove("hide");
    clearTimeout(this.hideTimer);
    if (workspace.fs && this.phase === "live") {
      this.hideTimer = setTimeout(() => {
        if (!bar.contains(document.activeElement)) bar.classList.add("hide");
      }, HIDE_DELAY_MS);
    }
  }

  /** Asks Rust for this session's idle verdict: warning banner in the last minute, close at the limit. */
  async checkIdle() {
    if (this.phase !== "live") {
      this.showIdleWarning(null);
      return;
    }
    const token = this.token;
    const verdict = await invoke("viewer_idle", { pcId: this.pc.id }).catch(() => null);
    if (!verdict || token !== this.token || this.phase !== "live") return;
    if (verdict.state === "expired") this.closeIdle();
    else this.showIdleWarning(verdict.state === "warn" ? verdict.secs_left : null);
  }

  /** `secsLeft` null hides the banner; a number shows "closes soon" with a countdown. */
  showIdleWarning(secsLeft) {
    const banner = this.el.querySelector(".idle-banner");
    if (secsLeft === null) {
      banner.hidden = true;
      this.idleWarned = false;
      return;
    }
    if (!this.idleWarned) {
      this.idleWarned = true;
      banner.innerHTML = `<span class="msg-text" role="alert">${ic("clock")}${t("view.idle_warn.text")}</span><b class="count" aria-hidden="true"></b><button class="btn sm primary" data-act="keep-alive">${t("view.idle_warn.keep")}</button>`;
      banner.hidden = false;
      if (!visibleIds().includes(this.pc.id)) toast(t("view.idle_warn.background", { name: this.pc.name }));
    }
    banner.querySelector(".count").textContent = `${secsLeft} s`;
  }

  /** "Stay connected": restarts this session's idle count. */
  keepAlive() {
    invoke("viewer_keep_alive", { pcId: this.pc.id }).catch(() => {});
    this.showIdleWarning(null);
    this.canvas.focus({ preventScroll: true });
  }

  /** The idle limit is reached: leave this PC (same path as Disconnect) and say why on the tab. */
  closeIdle() {
    this.showIdleWarning(null);
    this.token += 1;
    this.stopRetrying();
    this.releaseKeys();
    this.pipeline?.close();
    this.pipeline = null;
    this.phase = "idle";
    invoke("viewer_disconnect", { pcId: this.pc.id }).catch(() => {});
    this.paint();
    this.el.querySelector(".overlay [data-act]")?.focus({ preventScroll: true });
  }

  requestKeyframe() {
    invoke("viewer_request_keyframe", { pcId: this.pc.id }).catch(() => {});
  }

  /** A background tab stops its video stream; coming back asks for a fresh picture. */
  setActive(on) {
    if (on === this.active) return;
    this.active = on;
    invoke("viewer_set_active", { pcId: this.pc.id, active: on }).catch(() => {});
    if (on) this.requestKeyframe();
    else this.releaseKeys();
    this.syncClipboard();
  }

  newPipeline() {
    this.pipeline?.close();
    this.pipeline = new VideoPipeline(this.canvas, {
      onFirstFrame: () => {
        this.screenUnavailable = false;
        this.phase = "live";
        this.stopRetrying();
        this.paint();
      },
      onNeedKeyframe: () => this.requestKeyframe(),
      onStats: ({ fps, decodeMs }) => {
        this.fps = fps;
        this.decodeMs = decodeMs;
        this.paintStats();
      },
      onUnsupported: () => {
        this.phase = "unsupported";
        this.paint();
      },
    });
  }

  async handleMessage(message) {
    if (message instanceof ArrayBuffer || ArrayBuffer.isView(message)) {
      this.pipeline?.push(parseFrame(message));
      return;
    }
    switch (message.type) {
      case "config":
        await this.pipeline?.configure(message.codec);
        this.hardware = this.pipeline?.hardware ?? null;
        break;
      case "cursor_shape":
        this.cursor.setShape(message);
        break;
      case "cursor_pos":
        this.cursor.setPos(message);
        break;
      case "rtt":
        this.rtt = message.ms;
        break;
      case "monitors":
        this.screens = message.screens;
        this.activeScreen = message.active;
        this.paint();
        break;
      case "features":
        this.systemKeys = message.systemKeys;
        break;
      case "status":
        this.onStatus(message.online);
        break;
      case "notice":
        this.onHostNotice(message.kind);
        break;
      case "closed":
        if (this.phase === "live" || this.phase === "connecting" || this.phase === "lost") this.enterLost();
        break;
      default:
    }
  }

  onStatus(online) {
    this.screenUnavailable = !online;
    this.paint();
  }

  onHostNotice(kind) {
    const name = this.pc.name;
    if (kind === "view_only_on") {
      this.hostViewOnly = true;
      this.control = false;
      this.paint();
      toast(t("view.toast.host_viewonly_on", { name }));
    } else if (kind === "view_only_off") {
      this.hostViewOnly = false;
      this.paint();
      toast(t("view.toast.host_viewonly_off"));
    } else if (["clipboard_too_large", "clipboard_too_large_remote", "secure_attention_blocked", "secure_attention_unavailable"].includes(kind)) {
      toast(t(`view.toast.${kind}`));
    } else if (kind === "disconnected_by_host") {
      this.token += 1;
      this.stopRetrying();
      this.pipeline?.close();
      this.pipeline = null;
      this.phase = "ended";
      this.paint();
      this.el.querySelector(".overlay [data-act]")?.focus({ preventScroll: true });
    }
  }

  async startSession() {
    const token = ++this.token;
    const channel = newChannel();
    channel.onmessage = (message) => {
      if (token !== this.token) return;
      this.chain = this.chain.then(() => this.handleMessage(message)).catch(() => {});
    };
    this.newPipeline();
    // The new session states its own rules; control the user had stays unless it says view only.
    this.hostViewOnly = false;
    this.clipboardOn = false; // a new link starts without sharing
    this.screens = [];
    this.systemKeys = false;
    if (!this.outage) this.phase = "connecting";
    this.paint();
    await invoke("viewer_connect", { pcId: this.pc.id, resume: !!this.outage, events: channel });
    if (token !== this.token) return;
    this.phase = this.phase === "lost" ? "connecting" : this.phase;
    // The backend only knows the session from here on; tell it again whether to share.
    this.clipboardOn = false;
    this.paint();
    // The tab may have been sent to the background while the link was still being set up.
    if (!this.active) invoke("viewer_set_active", { pcId: this.pc.id, active: false }).catch(() => {});
  }

  /** Takes over the connection this PC already has (the tab moved between windows). */
  async attach() {
    const token = ++this.token;
    const channel = newChannel();
    channel.onmessage = (message) => {
      if (token !== this.token) return;
      this.chain = this.chain.then(() => this.handleMessage(message)).catch(() => {});
    };
    this.newPipeline();
    this.paint();
    await invoke("viewer_attach", { pcId: this.pc.id, events: channel });
  }

  async attempt() {
    this.reason = "";
    this.dialing = true;
    const session = this.startSession();
    const token = this.token;
    try {
      await session;
    } catch (reason) {
      if (token !== this.token) return;
      this.reason = typeof reason === "string" ? reason : "";
      const final = this.outage ? this.outage.isFinal(this.reason) : ["unpaired", "denied", "no_answer"].includes(this.reason);
      if (final) this.fail();
      else this.enterLost();
    } finally {
      this.dialing = false;
    }
  }

  fail() {
    this.token += 1;
    this.stopRetrying();
    this.phase = "failed";
    this.paint();
  }

  /** The link is gone: wait, try again, and keep doing so for as long as a PC restart takes. */
  enterLost() {
    this.token += 1;
    this.releaseKeys();
    this.pipeline?.close();
    this.pipeline = null;
    this.outage ??= new Outage();
    clearTimeout(this.retryTimer);
    const delay = this.outage.nextDelay();
    if (delay === null) {
      this.reason = "";
      this.fail();
      return;
    }
    this.phase = "lost";
    this.dialing = false;
    this.nextAt = Date.now() + delay;
    this.retryTimer = setTimeout(() => this.attempt(), delay);
    if (!this.lostTimer) {
      this.seenOnline = true;
      this.lostTimer = setInterval(() => this.watchLost(), LOST_TICK_MS);
    }
    this.paint();
  }

  nextText() {
    const secs = Math.ceil((this.nextAt - Date.now()) / 1000);
    return this.dialing || secs <= 0 ? t("view.lost.dialing") : t("view.lost.next", { s: secs });
  }

  /** Counts down, and dials at once when the PC list sees the PC come back. */
  async watchLost() {
    if (this.phase !== "lost") return;
    const line = this.el.querySelector("[data-next]");
    if (line) line.textContent = this.nextText();
    const pcs = await invoke("list_pcs").catch(() => null);
    const status = pcs?.find((p) => p.id === this.pc.id)?.status;
    if (!status || this.phase !== "lost") return;
    const online = status === "online" || status === "warning";
    const back = online && !this.seenOnline;
    this.seenOnline = online;
    if (back) this.dialNow();
  }

  dialNow() {
    if (this.dialing) return;
    clearTimeout(this.retryTimer);
    this.nextAt = Date.now();
    this.attempt();
  }

  stopRetrying() {
    clearTimeout(this.retryTimer);
    clearInterval(this.lostTimer);
    this.lostTimer = 0;
    this.outage = null;
  }

  /** "Try now" while lost; a fresh start from the other end states. */
  retryNow() {
    if (this.phase === "lost") {
      this.dialNow();
      return;
    }
    this.stopRetrying();
    this.attempt();
  }

  setControl(on) {
    const switchEl = () => this.el.querySelector("[data-ctl]");
    if (this.hostViewOnly) {
      this.paint();
      toast(t("view.hostviewonly.tip", { name: this.pc.name }));
      switchEl()?.focus({ preventScroll: true });
      return;
    }
    // Release while input still flows, or the watched PC keeps the keys down.
    if (!on) this.releaseKeys();
    this.control = on;
    this.paint();
    toast(on ? t("view.toast.control") : t("view.toast.viewonly"));
    switchEl()?.focus({ preventScroll: true });
  }

  /** Ends this connection and frees its decoder and timers. */
  async dispose({ keepLink = false } = {}) {
    this.token += 1;
    this.stopRetrying();
    clearTimeout(this.hideTimer);
    clearInterval(this.idleTimer);
    this.releaseKeys();
    this.resizeObserver.disconnect();
    this.cursor.close();
    syncGrab();
    this.pipeline?.close();
    this.pipeline = null;
    this.el.remove();
    if (!keepLink) await invoke("viewer_disconnect", { pcId: this.pc.id }).catch(() => {});
  }
}

/** Builds the viewer for a PC (one pane, canvas, decoder, channel and input binding each). */
export function createViewer(pc) {
  return new Viewer(pc);
}

// ---------- system key grab ----------

/** The PC whose session gets every key; "" while this PC keeps its keyboard. */
let grabbed = "";

/** In full screen with control on, the focused PC gets Win, Alt+Tab and the like too. */
export function syncGrab() {
  const v = focusedViewer();
  const wanted = S.settings.grab_system_keys && workspace.fs && S.screen === "viewer"
    && document.hasFocus() && v?.canSendKeys ? v.pc.id : "";
  if (wanted === grabbed) return;
  grabbed = wanted;
  invoke("viewer_grab_keys", { pcId: wanted || null }).catch(() => {});
}

window.addEventListener("blur", () => {
  focusedViewer()?.releaseKeys();
  syncGrab();
});
window.addEventListener("focus", syncGrab);

window.__TAURI__.event?.listen("grab-exit", () => {
  if (workspace.fs) toggleFullscreen();
});

// ---------- workspace: which viewers are shown ----------

const markFocus = () => {
  for (const v of viewers.values()) {
    v.el.classList.toggle("focused", workspace.split && v.pc.id === workspace.focus);
    v.syncClipboard();
  }
  syncGrab();
};

export function setFocus(pcId) {
  if (workspace.focus === pcId) return;
  focusedViewer()?.releaseKeys();
  workspace.focus = pcId;
  markFocus();
  hooks.change();
}

/** Tells the backend which sessions are on screen; the rest stop streaming. */
export function syncActive() {
  // First: releases of grabbed keys must leave before a session is paused.
  syncGrab();
  const visible = visibleIds();
  for (const v of viewers.values()) v.setActive(visible.includes(v.pc.id));
}

/** Puts the visible pane(s) into the workspace and refreshes tabs and activity. */
export function layout() {
  // Leaving the viewer screen or switching tabs must not keep the keyboard.
  queueMicrotask(syncGrab);
  const host = $("#workspace");
  if (host && workspace.active) {
    const shown = (workspace.split ? workspace.pair : [workspace.active]).map((id) => viewers.get(id).el);
    host.className = `workspace${workspace.split ? " two-up" : ""}`;
    host.replaceChildren(...shown);
    markFocus();
  }
  syncActive();
  hooks.change();
}

function renderViewer() {
  if (!workspace.active) {
    go("list");
    return;
  }
  mountApp(`<main class="workspace" id="workspace"></main>`, `app immersive${workspace.fs ? " fs" : ""}`);
  // Panes outlive screen changes, so their texts are refreshed here (language may have changed).
  for (const v of viewers.values()) v.paint();
  layout();
}

/** Makes a tab the visible one (in two-up mode it takes the focused side). */
export function selectSession(pcId) {
  if (workspace.split && !workspace.pair.includes(pcId)) {
    workspace.pair[Math.max(0, workspace.pair.indexOf(workspace.focus))] = pcId;
  }
  workspace.active = pcId;
  workspace.focus = pcId;
  if (S.screen === "viewer") layout();
  else go("viewer");
}

/** Opens a PC as a new tab, or switches to its tab when it is already open. */
export function openViewer(pcId) {
  if (isPopped(pcId)) {
    popOut(pcId); // brings its window to the front
    return;
  }
  if (viewers.has(pcId)) {
    selectSession(pcId);
    return;
  }
  const pc = S.pcs.find((p) => p.id === pcId);
  if (!pc || pc.status === "offline" || pc.status === "connecting") return;
  const viewer = createViewer(pc);
  viewers.set(pcId, viewer);
  workspace.order.push(pcId);
  selectSession(pcId);
  viewer.attempt();
}

/** Takes back a PC whose separate window was closed; the connection stays up throughout. */
export async function adoptViewer(pc) {
  if (viewers.has(pc.id)) return;
  const viewer = createViewer(pc);
  viewers.set(pc.id, viewer);
  workspace.order.push(pc.id);
  selectSession(pc.id);
  try {
    await viewer.attach();
  } catch {
    await closeSession(pc.id); // nothing left to take over
  }
}

/** Shows two open PCs side by side (a saved workspace had them that way). */
export function showPair(pair) {
  if (pair.length !== 2 || !pair.every((id) => viewers.has(id))) return;
  Object.assign(workspace, { split: true, pair: [...pair], active: pair[0], focus: pair[0] });
  if (S.screen === "viewer") layout();
  else go("viewer");
}

/**
 * Closes one session; the others stay connected. The last one returns to the PC list.
 * `keepLink` only removes it from this window.
 */
export async function closeSession(pcId, { keepLink = false } = {}) {
  const viewer = viewers.get(pcId);
  if (!viewer) return;
  const at = workspace.order.indexOf(pcId);
  viewers.delete(pcId);
  workspace.order.splice(at, 1);
  const next = workspace.order[Math.min(at, workspace.order.length - 1)] ?? null;
  const side = workspace.pair.indexOf(pcId);
  if (workspace.split && side >= 0) {
    const spare = workspace.order.find((id) => !workspace.pair.includes(id));
    if (spare) workspace.pair[side] = spare;
    else workspace.split = false;
  }
  if (workspace.active === pcId) workspace.active = workspace.split ? workspace.pair[0] : next;
  if (workspace.focus === pcId) workspace.focus = workspace.active;
  if (workspace.split && !workspace.pair.includes(workspace.focus)) workspace.focus = workspace.pair[0];
  await viewer.dispose({ keepLink });
  if (!workspace.order.length) {
    if (POPOUT) {
      await appWindow().close();
      return;
    }
    if (workspace.fs) await toggleFullscreen();
    Object.assign(workspace, { active: null, focus: null, split: false, pair: [] });
    go("list");
    loadPcs();
    return;
  }
  if (S.screen === "viewer") layout();
  else hooks.change();
}

/** Two-up mode: the active tab next to the next one, or back to a single view. */
export function toggleSplit() {
  if (workspace.split) {
    workspace.split = false;
    workspace.active = workspace.focus ?? workspace.active;
  } else if (workspace.order.length > 1) {
    const other = workspace.order[(workspace.order.indexOf(workspace.active) + 1) % workspace.order.length];
    workspace.split = true;
    workspace.pair = [workspace.active, other];
    workspace.focus = workspace.active;
  }
  if (S.screen === "viewer") layout();
  else hooks.change();
}

export async function toggleFullscreen() {
  workspace.fs = !workspace.fs;
  await appWindow().setFullscreen(workspace.fs).catch(() => {});
  document.body.classList.toggle("fs", workspace.fs);
  $("#app").className = `app immersive${workspace.fs ? " fs" : ""}`;
  for (const v of viewers.values()) v.paint();
}

export function armHideAll() {
  for (const v of viewers.values()) v.armHide();
}

/** Buttons inside a pane act on that pane's viewer. */
export const viewerActions = {
  disconnect: (el) => hooks.close(paneViewer(el)?.pc.id),
  fs: () => toggleFullscreen(),
  "v-retry": (el) => paneViewer(el)?.retryNow(),
  "keep-alive": (el) => paneViewer(el)?.keepAlive(),
  "v-files": (el) => openRemoteFiles(paneViewer(el)?.pc.id),
  "demo-drop": (el) => invoke("demo_drop").catch(() => {}),
  "demo-toggle-screen": (el) => {
    const v = paneViewer(el);
    if (v) invoke("demo_status", { online: v.screenUnavailable }).catch(() => {});
  },
};

export const setControlFrom = (el) => paneViewer(el)?.setControl(el.checked);

screens.viewer = renderViewer;
