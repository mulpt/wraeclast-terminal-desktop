WRAECLAST TERMINAL — NATIVE DESKTOP APP (.exe & .dmg) BUILD GUIDE
==================================================================

This project wraps Wraeclast Terminal v7.5 in Tauri 2 with a 1:1 Rust backend
replacing server.py v1.3 (zero Python, zero terminal window, ~8 MB installer).

Desktop Features Included:
- All server.py v1.3 endpoints (/api/ninja/*, /api/scout/*, /api/ggg/cx,
  /api/trade2/* with 2s throttling, /api/item-icon 30-day disk cache, RAM-only POESESSID)
- Native OS clipboard grab (arboard) and external browser links
- System Tray icon with Always-on-Top toggle, Clear API Cache, and Close-to-Tray
- Global Hotkey: Ctrl+Shift+D (Windows) / Cmd+Shift+D (macOS) to focus the window

STEP 1 — DROP IN YOUR v7.5 HTML
-------------------------------
1. Unzip WraeclastTerminal_Desktop_Tauri2_v7.5.zip
2. Open your WCT_macOS_v7.5_CURRENT.zip (or WCT_Windows_v7.5_CURRENT.zip)
   and copy `wraeclast-terminal.html`.
3. Paste it into `WraeclastTerminal_Desktop_Tauri2/ui/wraeclast-terminal.html`
   (replacing the placeholder file).

STEP 2 — PUSH TO GITHUB & BUILD IN THE CLOUD
--------------------------------------------
1. Create a new PRIVATE GitHub repository (e.g. `wraeclast-terminal-desktop`).
2. Upload ALL files & folders from inside `WraeclastTerminal_Desktop_Tauri2/`
   — make sure the hidden `.github/workflows/build-desktop.yml` folder is included!
   (On macOS Finder press Cmd+Shift+. to see hidden folders, or use GitHub Desktop / git.)
3. In GitHub, open the `Actions` tab -> select `Build Desktop (.exe & .dmg)` ->
   click `Run workflow`.
4. Wait ~6–10 minutes for both jobs (Windows & macOS) to turn green.
5. Scroll to `Artifacts` at the bottom of the workflow run and download:
   - WraeclastTerminal-Windows-x64-exe  (contains the NSIS setup .exe)
   - WraeclastTerminal-macOS-Universal-dmg (works on Apple Silicon & Intel Macs)

STEP 3 — FIRST-LAUNCH UNSIGNED APP BYPASS (PERSONAL USE)
--------------------------------------------------------
- Windows: If SmartScreen shows "Windows protected your PC", click
  "More info" -> "Run anyway".
- macOS: Drag "Wraeclast Terminal.app" into Applications, then run once in Terminal:
    xattr -cr "/Applications/Wraeclast Terminal.app"
  Then double-click the app normally.

UPDATING LATER (v7.6, v7.7, ...)
--------------------------------
Simply replace `ui/wraeclast-terminal.html` in GitHub and re-run the workflow!
