# Desk-Remote · Release notes

The section that matches `VERSION` becomes the GitHub Release notes (`## X.Y.Z`). Versions are bumped
only when the owner asks for a build. See [release flow](docs/architecture/release.md).

## Unreleased

**New**
- A PC with more than one screen: pick the screen in the viewer's toolbar. The connection stays up, the choice is remembered for that PC, and an unplugged screen falls back to the main one. Everyone watching the same PC sees the same screen. Both ends need this version.
- "Send keys" menu (with control on): Ctrl+Alt+Del, Win, Alt+Tab, Ctrl+Shift+Esc, Win+L. Ctrl+Alt+Del works only with the agent installed as a service on a PC whose Windows policy allows services to send it.
- In full screen with control on, Win, Alt+Tab and similar keys go to the controlled PC; Ctrl+Alt+Enter leaves. It can be turned off ("Send system keys to the controlled PC").
- The picture follows the speed of the connection: on a slow line the PC lowers the bitrate (and, if needed, the frame rate) instead of letting old frames pile up, and raises it again when the line opens. Keys, mouse and cursor no longer wait behind video. Both ends need this version.
- A dropped session comes back by itself: quick retries first, then every 10 seconds for 10 minutes, long enough for the other PC to restart. The screen counts down to the next attempt and has "Retry now" and "Give up". It connects as soon as the PC is seen online again, keeps the control switch, and does not retry after a refusal, a removed pairing or a disconnect by the owner of the PC.
- Shared clipboard: text copied on the panel or on the controlled PC is available on both (up to 1 MiB). It works only for the focused tab with control on, never in view-only mode or on the lock/UAC screen, and skips content that password managers keep out of clipboard history. "Shared clipboard" can be turned off in the panel and in the agent's Settings window.
- Folders can be sent, with their subfolders and one progress bar; shortcuts and junctions are not followed.
- Files and folders can be fetched from the remote PC: the "Files" button of a session lists its drives and folders. It needs control, is off in view-only mode, can be turned off in the agent's Settings window, and every fetch is shown on the tray and logged. A fetch goes on while you work in another tab, the PC list or the settings. Both ends need this version.
- Files and folders can be dropped on the remote screen.
- Transfers show the time left and continue where they stopped after a dropped connection.
- Picture and input stay smooth during a transfer: it slows down when the line gets crowded.
- Releases announce which optional messages they understand, so a panel and an agent of different releases stay connected.
- Star a PC to keep it on top, and give it tags and a short note (the pencil button). The search box looks at names, tags and notes, and the list can be sorted by name or by last connection.
- Ctrl+K opens quick find: connect to a PC, send a file, open a workspace or go to Settings from the keyboard. While control of a remote screen is on, Ctrl+K goes to that PC; open quick find with its button in the viewer's toolbar.
- Workspaces: save the open tabs and the side-by-side view under a name and open them again with one click. A PC that was removed or cannot be reached is skipped.
- A tab can be moved to its own window, for example onto a second screen. The connection stays up, and closing that window brings the tab back.
- Closing a tab or the app while a file transfer is running asks first.

**Fixed**
- Turning control off while a key was held no longer leaves that key pressed on the controlled PC.
- After an automatic reconnect the panel's clipboard no longer overwrites what was copied on the controlled PC meanwhile.
- Libraries with published security advisories were updated, including the one behind the encrypted connection (`snow`).

## 0.1.2

**New**
- The session helper is its own program, `DeskRemote-Session.exe`; Task Manager lists it as "Desk-Remote Session Helper" instead of a second "Agent".
- The Connection tab shows devices online and the total number of tailnet devices separately.
- The tray menu has a Settings window (device name, language, sign-in start, service start, auto-update, unattended access, view-only, upload limit, paired panels); changes are accepted only from the signed-in user's session helper.

**Changed**
- The agent program is now `DeskRemote-Agent.exe` (was `DeskRemote-Ajan.exe`); an upgrade carries an existing install over to the new name.
- The tray menu no longer lists the version; it is in Settings and About.
- Each release carries a one-line `.sha256` file per installer so the website can show a checksum.

**Fixed**
- The remote mouse and picture no longer freeze for about a second every few seconds: periodic keyframes (about 470 KB at 1080p) stalled the whole link on a home upload line. The agent now sends a keyframe every 30 seconds instead of every 2, and on demand when a viewer joins or loses a frame.
- The panel's Updates tab installs a ready update: the "Update" button is shown, the installer starts with the Windows permission prompt, and a failed start is shown instead of doing nothing.

## 0.1.1

**New**
- Remote screen now shows and controls the Windows UAC prompt and the lock screen (secure desktop); no setting, the connection no longer drops.
- Task Manager shows every Desk-Remote program with its own name and the Desk-Remote icon (Agent, Tailnet Helper, Relay, panel).

**Fixed**
- The panel no longer slows the whole PC when idle: it leaked a network-discovery service on every scan. Scans now run every 30 s and the interface stops its timers while hidden.
- The "paired panel connected" balloon appears once per connection instead of repeatedly.
- The portable agent starts at sign-in.

## 0.1.0

**New**
- First Windows release: the agent installer (SYSTEM service plus session helper) and the panel installer.
- Remote screen, keyboard and mouse over the owner's private Tailscale network; PCs can be renamed in the panel.
- Send files to a PC from the Windows 11 Explorer right-click menu.
- Turkish and English interface, ink and petrol themes with system, light and dark modes.

**Notes**
- The installers are not code-signed; Windows SmartScreen warns on first run (More info > Run anyway).
