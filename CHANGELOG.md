# Changelog

## 0.1.109 (fork, 2026-12-30)

- The keyboard indicator follows the focused application's input locale. The bar uses it to choose the next profile, requests a cross-language change from the focused control, and logs the observed result for bar clicks and Win+Space.

## 0.1.108 (fork, 2026-12-30)

- The keyboard button can cycle between Windows input profiles such as Vietnamese Telex and US English. The bar rereads the keyboard of the focused app after a switch.

## 0.1.107 (fork, 2026-12-28)

- Dark monochrome system tray icons (such as black line icons from Dropbox, Claude or ChatGPT, or solid dark circles with inner dark lettering such as MEGA when Windows is in Light mode) are automatically inverted in luminance on dark surfaces while keeping alpha anti-aliasing and inner detail contrast. Colored icons, already-light icons and icons on light surfaces are left untouched. Both the hidden tray card and pinned tray icons on the bar share the same path.
- The hovered and keyboard-selected cells in the system tray card have clearer contrast (higher hover highlight plus a subtle outline on the hovered cell), and the hidden tray card draws a subtle 1 px outline on dark surfaces when `thin_border` is off.
- No new config keys were added, so rolling back to `0.1.106` needs no changes to `config.toml`.

## 0.1.106 (fork, 2026-12-28)

- Every account in Settings > AI and GitHub > "Accounts on the bar" has a Rename button, including Claude and accounts that are off. Enter or a click elsewhere saves, Esc cancels, and a blank name brings back the default one. The bar, the card, the right-click menu and Settings change at once.
- Names are saved in the existing `[quota.names]`. Comments, other names and other keys stay as they are. Names typed in Settings are cut at 40 characters.
- A name you gave shows on the bar even when it is the only account of its tool there. Before, the bar showed names only with two or more accounts of the same tool.

## 0.1.105 (fork, 2026-12-28)

- With the AI Usage Monitor page as the source, you choose which accounts are on the bar and in what order. Drag an account on the bar, or drag its row in Settings > AI and GitHub, where each account also has a switch. Right-clicking the cluster has the same switches. Clicking an account still opens the card. To drag the whole cluster, hold its edge or a gap between accounts.
- The choice is saved in the new `accounts` key of `[quota]`, for example `accounts = ["claude/main", "codex/work"]`. Without it, the bar follows `show` exactly as before.
- Once you choose, new accounts on the page stay off the bar until you turn them on. A chosen account that is missing from the page keeps its place.
- When the chosen accounts do not fit, the last ones become `+2` or similar, instead of the cluster disappearing.
- The card still lists every account, and Claude tokens today.
- 0.1.104 and older refuse a `config.toml` that has `accounts` in `[quota]`. Remove that line before going back.

## 0.1.104 (fork, 2026-12-28)

- AI usage can come from the AI Usage Monitor page running on this PC. Pick it in Settings > AI and GitHub, or set `source = "monitor"` in `[quota]`. Pilune then asks neither Claude Code, Codex, Antigravity nor T3 Code for limits. The default is still to ask the tools.
- The card lists every account of that page with its own windows, including 30-day ones. Missing numbers are shown as missing, old ones are dimmed, and a passed reset is not counted as 0% until the source confirms it.
- When the page is closed, the last numbers stay, dimmed, with a message. Pilune does not go back to asking the tools.
- The page is read every two minutes. It fetches new numbers only when you press Refresh in the card.
- `[quota.names]` names accounts, `hidden` leaves limits out, and `show` accepts single accounts such as `"codex/work"`. Settings backups leave the names out.
- Claude tokens today stay in the card and are still counted on this PC, whichever source is used.
- Reset times a week or more away show the date instead of the weekday.
- 0.1.103 and older refuse a `config.toml` that has the new `[quota]` keys. Remove `source`, `address`, `hidden` and `[quota.names]` before going back.

## 0.1.103 (fork, 2026-12-28)

- AIMP shows up on the pill and in the music panel with title, artist, album, cover and progress. Play, pause, previous, next and seeking work, and so do the buttons in its window preview. Nothing needs to be installed or changed in AIMP.
- AIMP takes part in the same choice as other players: playing beats paused, and a video does not replace playing music.
- Songs without a title show their file name, without folder and extension.
- With lyrics turned on, the title, artist and length of AIMP songs go to lrclib.net, as for every other music app.

## 0.1.102 (fork, 2026-12-28)

Includes everything in 0.1.1 and 0.1.2 of the original Pilune, listed below. Updates still come only from hoxuanthang/pilune.

## 0.1.100 (fork, 2026-12-28)

Modified version of Pilune 0.1.0, maintained at hoxuanthang/pilune since 2026-12-28. A last number of 100 or more marks a fork build.

- Updates come only from the releases of hoxuanthang/pilune. An installer already downloaded by the original Pilune is ignored.
- GitHub Actions builds `Pilune-Setup.exe` and its SHA-256 for every pull request.

## 0.1.2 (2026-12-28)

- The bar starts simple: Start, your apps and the status icons. Projects, PC usage, AI usage, GitHub and the wallpaper button are still in Settings > Bar > Widgets. If you never changed the old layout, you get the simple one too.
- The main panel starts with everyday tiles only. The coding ones are in Settings > Pill and notch.
- Clicking the input language on the bar switches it in every app, including Japanese and other input methods, and the label no longer lags one language behind.
- Moving the bar to the bottom gives the space at the top back even when something else still sits at the bottom, and space left behind by a bar that is gone is cleaned up.
- Settings opens on an Overview page: click a part of the miniature screen, or pick what you want to change, to go straight to its settings.
- Everything about the bar is on one page, split into Style and Widgets. Theme and text keeps only colors, text size, language and motion.
- Every settings page says in one line what it covers.

## 0.1.1 (2026-12-28)

- Settings has a Pill and notch page with the shape, position and hiding options first. Open it from the side list, by right-clicking the pill, by clicking the pill in the bar layout, or by searching for "notch".
- Bar position and language are no longer hidden under Advanced.
- Start shows the login name for accounts without a display name, and right-clicking the Windows button opens Pilune settings.
- The bar survives a moment without any display, such as locking a remote session.
- Startup apps on blocked or unreachable paths are no longer called missing, and missing air quality is no longer shown as good.
- Wi-Fi now explains blocked location access and links to Windows settings.
- Settings > About can copy system details and recent error codes for a bug report without sending anything.
- Game controllers show their battery: Xbox (four levels, or a percentage over Bluetooth), DualSense, DualShock 4, Switch Pro and Joy-Con.
- Device batteries can read standard HID reports and more Logitech peripherals, distinguish full from charging, and copy HID details for troubleshooting.
- The space of a bar or pill moved to the other edge is released again.
- The Sleep button works on PCs with Modern Standby, and the power buttons stay in place while asking to confirm.
- A bolt marks mice, keyboards and headphones that are charging.
- Vietnamese typing apps keep their own tray icon, and a newly installed one appears on the bar by itself.

## 0.1.0 (2026-12-28)

First version.

- Bar with app icons, window previews, its own system tray and 48 widgets, on every monitor. Drag items to reorder them, and right-click empty space for the quick menu.
- Pill with clock, music, timers, downloads, agents and the main panel. Scroll or drag between pages, and build your own.
- Windows notifications on the pill, with replies and app actions.
- Lyrics that light up word by word, and optional animated covers.
- Start with search, calculator and commands, Alt+Tab, window layouts and Control Center with Wi-Fi, Bluetooth, sound, displays and batteries.
- Clipboard history, screenshots with text recognition, a file shelf, file sorting and downloads.
- Focus sessions, calendar with meeting links, mail, subscriptions and a teleprompter.
- Task manager and cleanup tools.
- Coding agents, AI usage limits, dev ports, Docker, Git, GitHub, a drop-down terminal and AI chat.
- 29 plugins, 1,276 gallery themes and wallpapers for each display.
- English and Vietnamese.
- An installer that needs no administrator rights, updates from GitHub Releases checked by SHA-256, and an optional administrator helper.
