#!/bin/sh
# Installs the Dispatcher CLI, `dispatch`, from a GitHub release.
#
#   curl -fsSL https://dispatche.rs/install | sh
#   curl -fsSL https://dispatche.rs/install | sh -s -- --version 0.2.0 --dir ~/bin
#
# Options (a flag wins over its environment variable):
#   --version X   DISPATCH_VERSION       release to install (default: the latest)
#   --dir DIR     DISPATCH_INSTALL_DIR   where to put dispatch (default: ~/.local/bin)
#   --help        print this help
#
#   DISPATCH_DOWNLOAD_BASE  base URL of the release assets, for mirrors and
#                           testing; files are fetched from
#                           <base>/v<version>/dispatch-<version>-<target>.tar.gz
#                           (default: the GitHub releases download URL)
#   NO_COLOR                plain output even on a terminal
#
# Supported: macOS (arm64, x86_64) and Linux with glibc 2.35+ (x86_64,
# aarch64). It never uses sudo. More ways to install: https://dispatche.rs/install
#
# The asset names follow scripts/package-cli.sh and the release workflow
# (.github/workflows/release.yml) in github.com/windlass-rs/dispatcher.
#
# Everything runs from `main` on the last line, so a partial download
# defines functions and runs nothing.

set -eu

REPO="windlass-rs/dispatcher"
PAGE="https://dispatche.rs/install"

usage() {
  cat <<'EOF'
Install the Dispatcher CLI (dispatch).

Usage:
  curl -fsSL https://dispatche.rs/install | sh
  curl -fsSL https://dispatche.rs/install | sh -s -- [options]

Options:
  --version X   release to install, e.g. 0.2.0 (default: the latest)
                env: DISPATCH_VERSION
  --dir DIR     install directory (default: ~/.local/bin)
                env: DISPATCH_INSTALL_DIR
  -h, --help    print this help

Environment:
  DISPATCH_DOWNLOAD_BASE  base URL of the release assets (mirrors, testing)
  NO_COLOR                no colored output

More ways to install, including the desktop app: https://dispatche.rs/install
EOF
}

# Output -------------------------------------------------------------------

setup_style() {
  if [ -t 1 ] && [ -z "${NO_COLOR:-}" ] && [ "${TERM:-dumb}" != dumb ]; then
    BOLD=$(printf '\033[1m')
    DIM=$(printf '\033[2m')
    YELLOW=$(printf '\033[33m')
    RED=$(printf '\033[31m')
    RESET=$(printf '\033[0m')
  else
    BOLD="" DIM="" YELLOW="" RED="" RESET=""
  fi
}

say() {
  printf '%s\n' "$*"
}

step() {
  printf '%s>%s %s\n' "$YELLOW" "$RESET" "$*"
}

note() {
  printf '%s%s%s\n' "$DIM" "$*" "$RESET"
}

warn() {
  printf '%swarning:%s %s\n' "$YELLOW" "$RESET" "$*" >&2
}

die() {
  printf '%serror:%s %s\n' "$RED" "$RESET" "$1" >&2
  shift
  for line in "$@"; do
    printf '       %s\n' "$line" >&2
  done
  exit 1
}

# Environment --------------------------------------------------------------

has() {
  command -v "$1" >/dev/null 2>&1
}

detect_target() {
  os=$(uname -s)
  arch=$(uname -m)

  case "$os" in
    Darwin)
      os_part="apple-darwin"
      # A shell under Rosetta reports x86_64 on Apple silicon.
      if [ "$arch" = x86_64 ] &&
        [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
        arch=arm64
      fi
      ;;
    Linux)
      os_part="unknown-linux-gnu"
      if is_musl; then
        die "Linux with musl libc (e.g. Alpine) isn't supported yet." \
          "The prebuilt dispatch needs glibc 2.35 or later." \
          "Build from source instead: $PAGE"
      fi
      ;;
    MINGW* | MSYS* | CYGWIN* | Windows_NT)
      die "Windows isn't supported by this script." \
        "See $PAGE for your options."
      ;;
    *)
      die "Unsupported operating system: $os." \
        "Prebuilt dispatch binaries exist for macOS and Linux." \
        "See $PAGE to build from source."
      ;;
  esac

  case "$arch" in
    x86_64 | amd64) arch_part="x86_64" ;;
    arm64 | aarch64) arch_part="aarch64" ;;
    *)
      die "Unsupported CPU architecture: $arch." \
        "Prebuilt dispatch binaries exist for x86_64 and arm64." \
        "See $PAGE to build from source."
      ;;
  esac

  TARGET="$arch_part-$os_part"
  OS="$os"
}

is_musl() {
  if ls /lib/ld-musl-* >/dev/null 2>&1; then
    return 0
  fi
  if has ldd && ldd --version 2>&1 | grep -qi musl; then
    return 0
  fi
  return 1
}

# Downloads ----------------------------------------------------------------

# download URL FILE
download() {
  if [ "$DOWNLOADER" = curl ]; then
    case "$1" in
      https://*) curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1" ;;
      *) curl -fsSL -o "$2" "$1" ;;
    esac
  else
    wget -q -O "$2" "$1"
  fi
}

# Prints the URL that URL finally redirects to.
final_url() {
  if [ "$DOWNLOADER" = curl ]; then
    curl -fsSLI --proto '=https' --tlsv1.2 -o /dev/null \
      -w '%{url_effective}' "$1"
  else
    wget -S --spider "$1" 2>&1 |
      sed -n 's/^ *[Ll]ocation: *\([^ ]*\).*$/\1/p' | tail -n 1 | tr -d '\r'
  fi
}

latest_version() {
  url="https://github.com/$REPO/releases/latest"
  # GitHub redirects /releases/latest to /releases/tag/v<version>, or to
  # /releases when nothing is published. No API call, so no rate limit.
  resolved=$(final_url "$url") ||
    die "Could not reach $url." \
      "Check your connection, or pass --version X."
  case "$resolved" in
    */releases/tag/v*) printf '%s\n' "${resolved##*/releases/tag/v}" ;;
    *)
      die "No release of Dispatcher has been published yet." \
        "Until the first one, build from source or follow" \
        "$PAGE for updates."
      ;;
  esac
}

sha256_of() {
  if has sha256sum; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif has shasum; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    die "Neither sha256sum nor shasum is installed;" \
      "one is needed to verify the download."
  fi
}

# expected_sha256 RELEASE_URL FILE
# Prints FILE's SHA-256 from FILE.sha256 in the release or, when that isn't
# there (older releases), from the release's SHA256SUMS.
expected_sha256() {
  if download "$1/$2.sha256" "$TMP_DIR/$2.sha256" 2>/dev/null; then
    sum=$(cut -d ' ' -f 1 <"$TMP_DIR/$2.sha256" | tr -d '\r\n')
    [ -n "$sum" ] || die "The checksum file $1/$2.sha256 is empty."
  elif download "$1/SHA256SUMS" "$TMP_DIR/SHA256SUMS" 2>/dev/null; then
    # Lines are "<sha256>  <file>" (or "<sha256> *<file>", binary mode).
    sum=$(awk -v f="$2" '{ sub(/\r$/, "") }
      $2 == f || $2 == "*" f { print $1; exit }' "$TMP_DIR/SHA256SUMS")
    [ -n "$sum" ] ||
      die "$1/SHA256SUMS has no checksum for $2; nothing was installed."
  else
    die "Could not download a checksum for $2; nothing was installed." \
      "Tried $1/$2.sha256" \
      "and   $1/SHA256SUMS"
  fi
  printf '%s\n' "$sum"
}

# Install ------------------------------------------------------------------

cleanup() {
  if [ -n "${TMP_DIR:-}" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}

# The directory as the user would write it: $HOME/... rather than /Users/me/...
pretty_dir() {
  case "$1" in
    "$HOME") printf '%s\n' '$HOME' ;;
    "$HOME"/*) printf '%s\n' "\$HOME/${1#"$HOME"/}" ;;
    *) printf '%s\n' "$1" ;;
  esac
}

# The user's shell: $SHELL, else their login shell from the passwd database
# (containers and `sudo -u` often leave SHELL unset), else nothing.
user_shell() {
  shell="${SHELL:-}"
  if [ -z "$shell" ] && command -v getent >/dev/null 2>&1; then
    shell=$(getent passwd "$(id -un 2>/dev/null)" 2>/dev/null | cut -d: -f7) || shell=""
  fi
  if [ -n "$shell" ]; then
    basename "$shell"
  fi
}

# Advice only: the script never edits shell startup files.
path_hint() {
  shown=$(pretty_dir "$1")
  line="export PATH=\"$shown:\$PATH\""
  say ""
  case "$(user_shell)" in
    zsh)
      warn "$shown is not on your PATH. Add it, then open a new terminal:"
      say "  echo '$line' >> ~/.zshrc"
      ;;
    bash)
      # macOS terminals start login shells (~/.bash_profile); Linux desktop
      # terminals start non-login shells, which read ~/.bashrc.
      if [ "$OS" = Darwin ]; then
        rc="~/.bash_profile"
      else
        rc="~/.bashrc"
      fi
      warn "$shown is not on your PATH. Add it, then open a new terminal:"
      say "  echo '$line' >> $rc"
      ;;
    fish)
      warn "$shown is not on your PATH. Add it (for this and new shells):"
      say "  fish_add_path $shown"
      return
      ;;
    *)
      # ~/.profile is read by login shells only: it applies at the next login.
      warn "$shown is not on your PATH. Add it to your shell's startup file, for example:"
      say "  echo '$line' >> ~/.profile"
      note "(~/.profile takes effect at your next login.)"
      ;;
  esac
  note "For this terminal only, run: $line"
}

main() {
  setup_style

  version="${DISPATCH_VERSION:-}"
  install_dir="${DISPATCH_INSTALL_DIR:-}"

  while [ $# -gt 0 ]; do
    case "$1" in
      -h | --help)
        usage
        exit 0
        ;;
      --version | --dir)
        [ $# -ge 2 ] || die "$1 needs a value. See --help."
        if [ "$1" = --version ]; then version="$2"; else install_dir="$2"; fi
        shift 2
        ;;
      --version=*)
        version="${1#--version=}"
        shift
        ;;
      --dir=*)
        install_dir="${1#--dir=}"
        shift
        ;;
      *)
        printf 'error: unknown option: %s\n\n' "$1" >&2
        usage >&2
        exit 2
        ;;
    esac
  done

  if [ -z "$install_dir" ]; then
    [ -n "${HOME:-}" ] || die "HOME is not set; pass --dir DIR."
    install_dir="$HOME/.local/bin"
  fi
  version="${version#v}"

  detect_target

  if has curl; then
    DOWNLOADER=curl
  elif has wget; then
    DOWNLOADER=wget
  else
    die "This script needs curl or wget."
  fi
  has tar || die "This script needs tar."

  if has brew; then
    if [ "$OS" = Darwin ]; then
      note "Homebrew found. For the desktop app with dispatch on your PATH,"
      note "kept up to date by brew (Homebrew 7 asks you to trust the tap once):"
      note "  brew trust windlass-rs/tap"
      note "  brew install --cask windlass-rs/tap/dispatcher"
    else
      note "Homebrew found. To have brew keep dispatch up to date"
      note "(Homebrew 7 asks you to trust the tap once):"
      note "  brew trust windlass-rs/tap"
      note "  brew install windlass-rs/tap/dispatch"
    fi
    note "Installing the standalone CLI now."
    say ""
  fi

  if [ -z "$version" ]; then
    step "Finding the latest release"
    version=$(latest_version)
  fi

  base="${DISPATCH_DOWNLOAD_BASE:-https://github.com/$REPO/releases/download}"
  base="${base%/}"
  name="dispatch-$version-$TARGET"
  url="$base/v$version/$name.tar.gz"

  TMP_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t dispatch-install)
  trap cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

  step "Downloading dispatch $version for $TARGET"
  download "$url" "$TMP_DIR/$name.tar.gz" ||
    die "Could not download $url." \
      "Is version $version published, with a build for $TARGET?" \
      "Releases: https://github.com/$REPO/releases"

  step "Verifying the SHA-256 checksum"
  expected=$(expected_sha256 "$base/v$version" "$name.tar.gz")
  actual=$(sha256_of "$TMP_DIR/$name.tar.gz")
  if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
    die "Checksum mismatch for $name.tar.gz; nothing was installed." \
      "expected: ${expected:-(empty)}" \
      "actual:   $actual"
  fi

  tar -xzf "$TMP_DIR/$name.tar.gz" -C "$TMP_DIR" ||
    die "Could not extract $name.tar.gz."
  binary="$TMP_DIR/$name/dispatch"
  [ -f "$binary" ] || die "The archive has no $name/dispatch."

  step "Installing to $install_dir"
  mkdir -p "$install_dir" 2>/dev/null ||
    die "Could not create $install_dir." \
      "Pick another directory with --dir DIR."
  [ -w "$install_dir" ] ||
    die "$install_dir is not writable." \
      "Pick another directory with --dir DIR (this script never uses sudo)."
  # Copy next to the target, then rename: atomic, and safe while an old
  # dispatch (say, the daemon) is running.
  cp "$binary" "$install_dir/.dispatch.tmp.$$"
  chmod 755 "$install_dir/.dispatch.tmp.$$"
  mv -f "$install_dir/.dispatch.tmp.$$" "$install_dir/dispatch"

  installed="$install_dir/dispatch"
  reported=$("$installed" --version 2>/dev/null) ||
    die "Installed $installed, but it doesn't run on this system."

  say ""
  say "${BOLD}Installed $reported${RESET} ${DIM}($installed)${RESET}"

  case ":${PATH:-}:" in
    *":$install_dir:"* | *":${install_dir%/}:"*)
      found=$(command -v dispatch 2>/dev/null || true)
      if [ -n "$found" ] && [ "$found" != "$installed" ]; then
        say ""
        warn "$found comes first on your PATH and will run instead."
      fi
      ;;
    *) path_hint "$install_dir" ;;
  esac

  say ""
  say "Next steps:"
  say "  dispatch                                       get started"
  say "  dispatch get http://localhost:3000/health      send a request"
  say "  dispatch help agents                           use it from a coding agent"

  if [ "$OS" = Darwin ]; then
    say ""
    say "The desktop app, Dispatcher.app:"
    say "  brew trust windlass-rs/tap"
    say "  brew install --cask windlass-rs/tap/dispatcher"
    say "  or the DMG: https://github.com/$REPO/releases/latest"
    note "  (the cask also links dispatch; remove this copy if you use it)"
  fi
}

main "$@"
