#!/bin/bash
set -u

cd "$(dirname "$0")" || exit 1
SCRIPT_NAME="$(basename "$0")"

echo "========================================"
echo "  Wraeclast Terminal — Auto Git Push"
echo "========================================"
echo "Folder: $(pwd)"
echo ""

if ! git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  echo "[ERROR] This folder is not a Git repository."
  echo "Place $SCRIPT_NAME inside your cloned GitHub repo folder."
  echo ""
  read -r -p "Press Enter to close..."
  exit 1
fi

# Keep this helper script local-only (never uploaded to GitHub)
EXCLUDE_FILE="$(git rev-parse --git-dir)/info/exclude"
if [ -f "$EXCLUDE_FILE" ]; then
  if ! grep -qxF "$SCRIPT_NAME" "$EXCLUDE_FILE" 2>/dev/null; then
    printf '\n%s\n' "$SCRIPT_NAME" >> "$EXCLUDE_FILE"
  fi
fi

# ------------------------------------------------------------------------
# Auto-detect & rename browser/download-numbered files
# Handles: name_4.ext, name (1).ext, name 2.ext, name 11.34.17.ext,
#          name copy.ext, name copy 2.ext, name-1.ext
# ------------------------------------------------------------------------
normalize_downloaded_file() {
  local search_dir="$1"
  local dest_dir="$2"
  local base="$3"
  local ext="$4"
  local target_path="$dest_dir/$base.$ext"
  local matches=()
  local f fn rest

  [ -d "$search_dir" ] || return 0
  [ -d "$dest_dir" ] || return 0

  # Find numbered/copied variants in search_dir (newest first via ls -t)
  while IFS= read -r f; do
    [ -f "$f" ] || continue
    fn="$(basename "$f")"
    [ "$fn" = "$base.$ext" ] && continue
    # Strip prefix "$base" and suffix ".$ext"
    rest="${fn#"$base"}"
    rest="${rest%".$ext"}"
    # Match: _4, -2, " (1)", " 2", " 11.34.17", " copy", " copy 2"
    if [[ "$rest" =~ ^([_-][0-9]+|[[:space:]]+\([0-9]+\)|[[:space:]]+[0-9][0-9._-]*|[[:space:]]+copy([[:space:]]+[0-9]+)?)$ ]]; then
      matches+=("$f")
    fi
  done < <(ls -t "$search_dir"/"$base"*".""$ext" 2>/dev/null)

  if [ "${#matches[@]}" -eq 0 ]; then
    return 0
  fi

  local newest="${matches[0]}"
  echo "[AUTO-RENAME] $(basename "$newest") -> ${target_path#./}"
  mv -f "$newest" "$target_path"

  # Remove any older duplicate numbered downloads so junk files aren't pushed
  if [ "${#matches[@]}" -gt 1 ]; then
    local i
    for ((i=1; i<${#matches[@]}; i++)); do
      echo "[CLEANUP]     Removing older duplicate: $(basename "${matches[$i]}")"
      rm -f "${matches[$i]}"
    done
  fi
}

echo "Checking for browser-numbered downloads..."
if [ -d "./www" ] && [ -f "./package.json" ]; then
  # Mobile Capacitor repo (mulpt/wraeclast-terminal-mobile)
  normalize_downloaded_file "./www" "./www" "wraeclast-terminal" "html"
  normalize_downloaded_file "./www" "./www" "mobile-theme" "css"
  normalize_downloaded_file "./www" "./www" "mobile-runtime" "js"
  normalize_downloaded_file "./www" "./www" "mod-pools" "json"
  normalize_downloaded_file "./www" "./www" "index" "html"
  # Also catch files accidentally dropped into repo root and route to www/
  normalize_downloaded_file "." "./www" "wraeclast-terminal" "html"
  normalize_downloaded_file "." "./www" "mobile-theme" "css"
  normalize_downloaded_file "." "./www" "mobile-runtime" "js"
  normalize_downloaded_file "." "./www" "mod-pools" "json"
  # Also catch workflow files if dropped in .github/workflows/
  normalize_downloaded_file "./.github/workflows" "./.github/workflows" "build-android-apk" "yml"
  normalize_downloaded_file "./.github/workflows" "./.github/workflows" "build-ios-ipa" "yml"
else
  # OTA Updates repo (mulpt/wraeclast-updates)
  normalize_downloaded_file "." "." "wraeclast-terminal" "html"
  normalize_downloaded_file "." "." "version" "json"
  normalize_downloaded_file "." "." "mod-pools" "json"
  normalize_downloaded_file "." "." "WCT_UPDATES" "txt"
fi

# Clean macOS Finder metadata file if present
[ -f ".DS_Store" ] && rm -f ".DS_Store"
[ -f "www/.DS_Store" ] && rm -f "www/.DS_Store"

# ------------------------------------------------------------------------
# Safety check: verify SHA-256 matches version.json in OTA repo
# ------------------------------------------------------------------------
if [ -f "version.json" ] && [ -f "wraeclast-terminal.html" ]; then
  EXPECTED_SHA="$(sed -n 's/.*"sha256"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' version.json | head -n 1 | tr '[:upper:]' '[:lower:]')"
  if [ -n "$EXPECTED_SHA" ]; then
    if command -v shasum >/dev/null 2>&1; then
      ACTUAL_SHA="$(shasum -a 256 wraeclast-terminal.html | awk '{print tolower($1)}')"
    elif command -v sha256sum >/dev/null 2>&1; then
      ACTUAL_SHA="$(sha256sum wraeclast-terminal.html | awk '{print tolower($1)}')"
    else
      ACTUAL_SHA=""
    fi
    if [ -n "$ACTUAL_SHA" ]; then
      if [ "$ACTUAL_SHA" = "$EXPECTED_SHA" ]; then
        echo "[OK] SHA-256 verified: wraeclast-terminal.html matches version.json"
      else
        echo ""
        echo "[WARNING] SHA-256 MISMATCH between wraeclast-terminal.html and version.json!"
        echo "  version.json expects : $EXPECTED_SHA"
        echo "  HTML file actually is: $ACTUAL_SHA"
        echo "  (You may have replaced one file without replacing the other.)"
        echo ""
        read -r -p "Push anyway? (y/N): " ANS
        if [[ ! "$ANS" =~ ^[Yy]$ ]]; then
          echo "Push cancelled. Drop both matching files and double-click again."
          read -r -p "Press Enter to close..."
          exit 1
        fi
      fi
    fi
  fi
fi

BRANCH="$(git rev-parse --abbrev-ref HEAD)"
echo "Branch: $BRANCH"

# Build an automatic commit message from version.json or package.json
TIMESTAMP="$(date '+%Y-%m-%d %H:%M')"
COMMIT_MSG="Auto-update ($TIMESTAMP)"

if [ -f "version.json" ]; then
  DISP="$(sed -n 's/.*"displayVersion"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' version.json | head -n 1)"
  VER="$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' version.json | head -n 1)"
  if [ -n "$DISP" ] && [ -n "$VER" ]; then
    COMMIT_MSG="Update $DISP (v$VER) — $TIMESTAMP"
  elif [ -n "$VER" ]; then
    COMMIT_MSG="Update v$VER — $TIMESTAMP"
  fi
elif [ -f "package.json" ]; then
  VER="$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' package.json | head -n 1)"
  if [ -n "$VER" ]; then
    COMMIT_MSG="Mobile update v$VER — $TIMESTAMP"
  fi
fi

# Check for file changes
STATUS_OUT="$(git status --porcelain)"
if [ -n "$STATUS_OUT" ]; then
  echo ""
  echo "Changed files:"
  git status -s
  echo ""
  echo "Staging & committing: $COMMIT_MSG"
  git add -A
  if ! git commit -m "$COMMIT_MSG"; then
    echo ""
    echo "[ERROR] git commit failed."
    read -r -p "Press Enter to close..."
    exit 1
  fi
else
  echo "No new file edits to commit. Checking for unpushed commits..."
fi

echo ""
echo "Syncing with GitHub (origin/$BRANCH)..."
if ! git pull origin "$BRANCH" --no-rebase --no-edit -X ours; then
  echo ""
  echo "[ERROR] git pull failed. Check your internet connection or GitHub login."
  read -r -p "Press Enter to close..."
  exit 1
fi

echo ""
echo "Pushing to GitHub..."
if git push origin "$BRANCH"; then
  echo ""
  echo "========================================"
  echo "  SUCCESS! Pushed to origin/$BRANCH"
  echo "========================================"
else
  echo ""
  echo "[ERROR] git push failed. See error message above."
fi

echo ""
read -r -p "Press Enter to close..."
