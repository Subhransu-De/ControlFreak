<p align="center">
  <img src="https://raw.githubusercontent.com/Subhransu-De/ControlFreak/main/assets/logo.png" alt="ControlFreak mascot: a blue octopus holding two app windows, pressing a key and clicking a mouse cursor" width="240">
</p>

<h1 align="center">ControlFreak</h1>

<p align="center">Let your agents work for you.</p>

<p align="center">
  <a href="https://github.com/Subhransu-De/ControlFreak/releases"><img src="https://img.shields.io/github/v/release/Subhransu-De/ControlFreak?include_prereleases&amp;label=Release&amp;style=flat" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue?style=flat" alt="MIT License"></a>
  <a href="https://github.com/Subhransu-De/ControlFreak/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/Subhransu-De/ControlFreak/ci.yml?branch=main&amp;label=Build&amp;style=flat" alt="Build status"></a>
</p>

ControlFreak lets an AI agent use your Windows desktop. It is a computer-use
[MCP](https://modelcontextprotocol.io) server written in Rust. Your MCP client, such as Claude
Code, Codex, Claude Desktop, OpenCode or Pi, starts it on your computer and talks to it over
STDIO. The agent can take screenshots, read text with the Windows OCR engine on your computer,
find controls through UI Automation, and click, scroll and type in one window that it chose.

[Install](#install) · [Documentation](https://github.com/Subhransu-De/ControlFreak/blob/main/docs/README.md) · [Privacy](PRIVACY.md) ·
[Changelog](CHANGELOG.md)

## What it can do

- Capture displays, regions, and windows.
- Move, click, drag, and scroll the mouse across multiple displays.
- Send keyboard shortcuts and type Unicode text without using the clipboard.
- List, focus, capture, and wait for application windows.
- Read, find, wait for, and click on-screen text using the local Windows OCR engine. `click_text` clicks the box around the matched words, so a label in the middle of a line can be clicked.
- Find a window's controls through UI Automation with `find_elements`: role, name, enabled state, patterns and bounds in the pointer tools' coordinates. Invoke, toggle, expand or collapse one with `act_on_element` while its window is in front, or click it through the pointer tools.
- Run up to 16 input and wait steps on one window, including a final delay before the screenshot.
- Watch a small region for a visual response, read text after a scroll, or stop a control search at the first match. See [tool options](docs/tools.md) and the [client recovery example](examples/control-loop.mjs).
- Find windows on every Windows virtual desktop, and go to one with `focus_window`. `switch_virtual_desktop` moves one or more desktops (`steps`) left or right and ends the session, because the approved window is no longer on screen.
- Work in the approved window's own dialogs and popup menus, and in a dialog it owns from another process, such as a browser's file dialog, by naming that dialog. Any other process's window is refused.
- Target the taskbar, the desktop and the Start and Search surfaces. They are checked by window class and by the program that owns them, and there is still no tool that launches applications.
- Run observation-only with `--profile observe`, or serve only the tools you name with `--tools`. See [Restrict the tools](https://github.com/Subhransu-De/ControlFreak/blob/main/docs/install.md#restrict-the-tools).

See all 29 tools in the [tool reference](https://github.com/Subhransu-De/ControlFreak/blob/main/docs/tools.md).

## How it works

| See | Read | Act |
| --- | --- | --- |
| Screenshots of any display, region or window | Text on screen, read by Windows OCR on your computer | Clicks, drags, scrolls, keys and typing in the window it chose |
| Lists windows, displays and virtual desktops | Finds a label and clicks it by name | Up to 16 steps in one call |
| The controls of a window, through UI Automation | Roles, names and states of buttons, fields and rows | Invokes, toggles, expands or collapses a control, or clicks it |
| Waits for a window or a change on screen | Waits for text to appear or disappear | Works across multiple displays |

## Ask your agent to

| Task | What ControlFreak does |
| --- | --- |
| Fill in a form in a desktop app | Finds the window, clicks each field and types the values. |
| Click **Save** in any app | Reads the screen and clicks the label that matches. |
| Read the numbers off a dashboard | Captures the window and reads the text on your computer. |
| Wait for an export to finish | Watches the screen until "Done" appears. |
| Check the app it just built | Clicks through the app's window and takes a screenshot of each step. |
| Work across monitors and desktops | Finds windows on every display and switches virtual desktops. |

While an agent is in control, a blue pen line runs around every display, with words at the top
that say what the agent is doing. Press Esc while the agent is working, or click the **Stop agent** button beside the words, to stop it. While they say the agent is waiting, Esc goes to your application. The agent cannot press either: ControlFreak ignores injected input for both. After your stop, the agent can still read the screen but cannot send input until you press **Allow again** at the top of the screen with a mouse, touch or pen, or restart ControlFreak from your MCP client (its server restart control, or quit and reopen the client). With a screen reader or voice control, restart the client: Allow again takes only a mouse, touch or pen. Do not end the process by hand.

## Install

1. Download `ControlFreak-<version>.exe` from [Releases](https://github.com/Subhransu-De/ControlFreak/releases).
2. Run it and optionally select **Claude Code** or **Codex** to register ControlFreak using their official CLI commands, or copy each command to run yourself.
3. Restart those clients.

| Client | Command setup runs (PowerShell syntax) |
| --- | --- |
| Claude Code | `claude mcp add --scope user controlfreak -- '<install-dir>\controlfreak.exe'` |
| Codex | `codex mcp add controlfreak -- '<install-dir>\controlfreak.exe'` |

Setup never edits third-party configuration files directly. Needs Windows 10 (2004) or Windows 11 on x86-64. To skip installing, download `ControlFreak-<version>-portable.exe` instead and point your client at it. For Claude Desktop, OpenCode, Pi, the portable EXE and ZIP, silent install, manual setup and uninstall, see [Install and configure](https://github.com/Subhransu-De/ControlFreak/blob/main/docs/install.md).

## Privacy

Screenshots, OCR text, control names and window details go to your MCP client, which usually sends them to an
AI model. ControlFreak itself has no network code and keeps data only in memory. See
[PRIVACY.md](PRIVACY.md) for what it reads and keeps, and what setup changes.

## Documentation

Detailed reference for agents and client authors is in [`docs/`](https://github.com/Subhransu-De/ControlFreak/blob/main/docs/README.md):

- [Tools](https://github.com/Subhransu-De/ControlFreak/blob/main/docs/tools.md): every tool, targets, OCR matching, waits, results and errors.
- [Control sessions](https://github.com/Subhransu-De/ControlFreak/blob/main/docs/sessions.md): sessions, the indicator, stopping and elevated mode.
- [Install and configure](https://github.com/Subhransu-De/ControlFreak/blob/main/docs/install.md): everything about setup.

## License

ControlFreak is released under the [MIT License](LICENSE).
