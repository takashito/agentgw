#!/bin/sh
# Install agentgw: fetch the binary → put it in ~/.local/bin → check tmux and claude
#                  → write the service definition → start it.
#
#   scripts/install.sh [--from <binary>]
#
# **Runs on any machine.** The same script runs on the gateway (with the repo checked out)
# and on a machine that `add-machine` set up (no repo, no Rust). Only the binary's source differs:
#   1. --from <path>   a binary handed over (what add-machine copied with scp, or a local
#                      `cargo dist` build named on purpose)
#   2. curl from a GitHub release (**public repo: no auth, no gh**), checked against the
#      release's .sha256
#
# **This is for the first install.** Later versions arrive with `update` (in Slack, or
# `agentgw update` on the gateway), which replaces the binary on every machine in turn.
#
# A new machine installs with this one line:
#   curl -fsSL https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.sh | sh
# `sh -c "$(curl …)"`, `bash -c "$(curl …)"` and a downloaded file work too.
#
# **Plain POSIX sh**: `sh` is dash on Debian and Ubuntu and bash 3.2 on macOS. No arrays, no `[[`,
# no `local`, no `pipefail`.
#
# Asking for tokens, writing .env and generating the plist/unit happen in `agentgw install`
# (which has unit tests).
#
# Environment:
#   AGENTGW_STATE_DIR      state directory (default: ~/.local/state/agentgw)
#   AGENTGW_SERVICE_LABEL  launchd label (default: com.agentgw.bridge)
#   AGENTGW_REPO           repository to fetch releases from (default: takashito/agentgw)
#   AGENTGW_TAG            release tag to fetch (default: the latest release)
#   AGENTGW_LANG           ja for Japanese messages (default: English)
#   PREFIX                 where the binary goes (default: ~/.local/bin)
set -eu

# **The braces make sh read the whole file before it runs any of it.** Piped in, the script itself is
# on stdin: half a download must not run, and stdin is given back to the terminal below.
{
# dash doesn't run the EXIT trap when a signal ends it; bash does
trap 'exit 130' INT
trap 'exit 143' TERM

# Piped in (`curl … | sh`): the questions are answered at the terminal, so read from there. Only when
# someone is watching, and tried in a subshell first: a failed `exec` redirection ends a POSIX shell
case "${0##*/}" in
  sh|-sh|bash|-bash|dash|ash|ksh|zsh|-zsh)
    if [ ! -t 0 ] && [ -t 1 ] && (exec </dev/tty) 2>/dev/null; then exec </dev/tty; fi ;;
esac

raw="https://raw.githubusercontent.com/${AGENTGW_REPO:-takashito/agentgw}/main/scripts/install.sh"
state_dir="${AGENTGW_STATE_DIR:-$HOME/.local/state/agentgw}"

# Same rule as the binary: AGENTGW_LANG from the environment, then from the state .env.
lang="${AGENTGW_LANG:-}"
if [ -z "$lang" ] && [ -f "$state_dir/.env" ]; then
  lang="$(sed -n 's/^AGENTGW_LANG=//p' "$state_dir/.env" | tail -n 1 | tr -d '"'"'"' ')"
fi
case "$(printf '%s' "$lang" | tr '[:upper:]' '[:lower:]')" in
  ja|ja_*|ja-*|japanese) lang=ja ;;
  *)                     lang=en ;;
esac
# say "English" "日本語" — print the one for the current language.
say() { if [ "$lang" = ja ]; then printf '%s\n' "$2"; else printf '%s\n' "$1"; fi; }

from=""
while [ $# -gt 0 ]; do
  case "$1" in
    --from)   from="$2"; shift 2 ;;
    --from=*) from="${1#--from=}"; shift ;;
    *)        say "usage: install.sh [--from <binary>]" \
                  "使い方: install.sh [--from <バイナリ>]" >&2; exit 2 ;;
  esac
done

prefix="${PREFIX:-$HOME/.local/bin}"
target="$prefix/agentgw"

# **Don't rely on rustc** — machines have no Rust. Derive the triple from uname
# (same table as `triple_for` in src/fleet.rs)
host_triple() {
  case "$(uname -sm)" in
    "Darwin arm64")                echo "aarch64-apple-darwin" ;;
    "Darwin x86_64")               echo "x86_64-apple-darwin" ;;
    "Linux x86_64")                echo "x86_64-unknown-linux-musl" ;;
    "Linux aarch64"|"Linux arm64") echo "aarch64-unknown-linux-musl" ;;
    *)                             echo "" ;;
  esac
}

# **Don't rely on `command -v` alone.** A non-interactive ssh shell returns early from
# ~/.bashrc ("not interactive → return"), so ~/.local/bin added there is not on PATH.
# Prints nothing if not found.
#
# **Skip binaries in temporary directories.** Wrappers and shims sometimes live in /tmp or
# /var/folders; baking those into the service PATH breaks on the next reboot.
which_bin() {
  found="$(command -v "$1" 2>/dev/null || true)"
  case "$found" in
    /tmp/*|/var/folders/*|/private/var/folders/*) found="" ;;
  esac
  [ -n "$found" ] && echo "$found" && return 0
  for p in "$HOME/.local/bin/$1" "$HOME/.claude/local/$1" \
           "/usr/local/bin/$1" "/opt/homebrew/bin/$1" "/snap/bin/$1"; do
    [ -x "$p" ] && echo "$p" && return 0
  done
  return 1
}

# **Don't take over another implementation's state directory.** agentgw never creates a
# socket there, so a bridge.sock means it belongs to a different bot.
if [ -e "$state_dir/bridge.sock" ]; then
  if [ "$lang" = ja ]; then
    cat >&2 <<EOS
中止しました。

  $state_dir は別のボットが使っているディレクトリです(bridge.sock があります)。

このまま入れると、同じ Slack アプリに2つ目の接続ができます。Slack はメッセージを
2つの接続に振り分けるので、どちらのボットも返事をしたりしなかったりします。

別のディレクトリを指定してやり直してください:
  curl -fsSL $raw | AGENTGW_LANG=ja AGENTGW_STATE_DIR=\$HOME/.local/state/agentgw-dev sh
EOS
  else
    cat >&2 <<EOS
Stopped.

  $state_dir is in use by another bot (it has a bridge.sock).

Installing here would open a second connection to the same Slack app. Slack splits
messages between the two, so both bots would answer only some of the time.

Choose another directory and run again:
  curl -fsSL $raw | AGENTGW_STATE_DIR=\$HOME/.local/state/agentgw-dev sh
EOS
  fi
  exit 1
fi

# **This script doesn't build.** Building what gets shipped is `cargo dist`'s job.
triple="$(host_triple)"
binary=""
staging=""
# **End with `return 0`.** The last command of the EXIT trap sets the script's exit code —
# with an empty staging, `[ -n … ]` returns 1 and a successful run reports failure.
cleanup() { [ -n "$staging" ] && rm -rf "$staging"; return 0; }
trap cleanup EXIT

if [ -n "$from" ]; then
  # 1. A binary handed over (by add-machine). The caller has checked it's current
  [ -e "$from" ] || { say "Stopped. $from doesn't exist." "中止しました。$from がありません。" >&2; exit 1; }
  binary="$from"
  say "==> Installing the given binary: $binary" "==> 渡されたバイナリを入れます: $binary"
elif [ -n "$triple" ]; then
  repo="${AGENTGW_REPO:-takashito/agentgw}"
  staging="$(mktemp -d)"
  # 2. **curl from a release.** A public repo needs neither auth nor gh
  #    (`latest/download/<asset>` redirects to the latest release).
  #    Pin a version with AGENTGW_TAG=v0.19.0
  if command -v curl >/dev/null 2>&1; then
    if [ -n "${AGENTGW_TAG:-}" ]; then
      url="https://github.com/$repo/releases/download/$AGENTGW_TAG/agentgw-$triple"
    else
      url="https://github.com/$repo/releases/latest/download/agentgw-$triple"
    fi
    if curl -fsSL "$url" -o "$staging/agentgw-$triple" 2>/dev/null; then
      say "==> Downloaded $url" "==> ダウンロードしました: $url"
      # **Checked against the release's .sha256** — the same check `update` makes. A release made
      # before checksums were uploaded has none: say so and go on, so an older version can still be pinned
      if curl -fsSL "$url.sha256" -o "$staging/sum" 2>/dev/null; then
        want="$(tr -d ' \n' < "$staging/sum" | cut -c1-64 | tr 'A-F' 'a-f')"
        if command -v sha256sum >/dev/null 2>&1; then
          got="$(sha256sum "$staging/agentgw-$triple" | cut -d' ' -f1)"
        else
          got="$(shasum -a 256 "$staging/agentgw-$triple" | cut -d' ' -f1)"
        fi
        if [ "$got" != "$want" ]; then
          say "Stopped. The download doesn't match the release's checksum." \
              "中止しました。落とした物が release のチェックサムと合いません。" >&2
          say "  expected $want" "  期待 $want" >&2
          say "  got      $got" "  実際 $got" >&2
          exit 1
        fi
        say "  checksum matches" "  チェックサムが合いました"
      else
        say "  This release has no checksum to compare with (continuing)" \
            "  この release には照合するチェックサムがありません(続けます)"
      fi
      binary="$staging/agentgw-$triple"
      chmod 755 "$binary"
    fi
  fi
fi

if [ -z "$binary" ]; then
  if [ "$triple" = x86_64-apple-darwin ] || [ "$triple" = aarch64-unknown-linux-musl ]; then
    say "Stopped. There is no ready-made agentgw for this kind of machine yet ($(uname -sm)). Build it from source: https://github.com/takashito/agentgw#quick-start (under Details), or use an Apple Silicon Mac or an x86_64 Linux machine." \
        "中止しました。この種類のマシン($(uname -sm))用の、できあいの agentgw はまだありません。ソースから作るか(https://github.com/takashito/agentgw/blob/main/README.ja.md のクイックスタートの「詳細」)、Apple Silicon の Mac か x86_64 の Linux で使ってください。" >&2
  elif [ -z "$triple" ]; then
    say "Stopped. agentgw doesn't run on this system ($(uname -sm)). It runs on macOS and Linux, and on Windows as an extra machine: https://github.com/takashito/agentgw#windows-machines" \
        "中止しました。この OS では動きません($(uname -sm))。macOS と Linux で動きます。Windows は2台目からのマシンとして使えます: https://github.com/takashito/agentgw/blob/main/README.ja.md#windows-マシン" >&2
  elif ! command -v curl >/dev/null 2>&1; then
    say "Stopped. curl is needed. Install it, then run this again." \
        "中止しました。curl が要ります。入れてから、もう一度実行してください。" >&2
  else
    say "Stopped. Couldn't download agentgw. Check that this machine can open https://github.com, then run this again." \
        "中止しました。agentgw をダウンロードできませんでした。このマシンから https://github.com につながるかを確かめて、もう一度実行してください。" >&2
    say "  Tried: $url" "  試した URL: $url" >&2
  fi
  say "  To install a binary you have, pass it: curl -fsSL $raw | sh -s -- --from <binary>" \
      "  手元のバイナリを入れるなら名指ししてください: curl -fsSL $raw | AGENTGW_LANG=ja sh -s -- --from <バイナリ>" >&2
  exit 1
fi

say "==> Installing to $target" "==> $target に置きます"
mkdir -p "$prefix"
# **The source can be the target itself** (add-machine copies to ~/.local/bin/agentgw and
# points --from at it). Moving the target aside first would delete it, so copy it away first
if [ -e "$target" ] && [ "$binary" -ef "$target" ]; then
  keep="$(mktemp)"
  cp "$binary" "$keep"
  binary="$keep"
  trap 'cleanup; rm -f "$keep"' EXIT
fi
# A running binary can't be overwritten (Text file busy). Move it aside first
if [ -e "$target" ]; then
  mv -f "$target" "$target.old"
fi
cp "$binary" "$target"
chmod 755 "$target"
rm -f "$target.old"
# The macOS firewall, Gatekeeper and TCC all identify an executable by its signature; an
# unsigned one is "an unknown executable" every time. No sudo needed.
#
# **Keep the identity fixed.** An ad-hoc signature (`--sign -`) is identified by the content
# hash (cdhash), so every reinstall looks like a new app and every permission resets (the
# Desktop / other apps' data prompts come back on each start). Signing with one fixed
# self-signed certificate in the login keychain makes the requirement
# `identifier + certificate leaf`, which survives reinstalls. `--identifier` is needed too:
# the default identifier comes from the Mach-O UUID and changes with every build.
# Other systems have no codesign; skip quietly.
sign_id="${SIGN_IDENTITY:-agentgw dev}"

# Create the certificate (**once per machine**; later runs find it).
# macOS asks for the keychain password (to import the key and to trust it for code signing),
# so this **only runs at an interactive terminal**. If it fails we fall back to ad-hoc.
make_signing_identity() {
  keychain="$HOME/Library/Keychains/login.keychain-db"
  work="$(mktemp -d)"
  if security find-certificate -c "$sign_id" >/dev/null 2>&1; then
    # The certificate exists (the last run stopped before trusting it). Reuse it
    security find-certificate -c "$sign_id" -p > "$work/cert.pem"
  else
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
      -keyout "$work/key.pem" -out "$work/cert.pem" -subj "/CN=$sign_id" \
      -addext "basicConstraints=critical,CA:false" \
      -addext "keyUsage=critical,digitalSignature" \
      -addext "extendedKeyUsage=critical,codeSigning" 2>/dev/null || { rm -rf "$work"; return 1; }
    # **Don't leave the password empty.** security(1) rejects an empty-password p12 with
    # "MAC verification failed". -legacy is needed too (security can't read AES-256 p12s)
    openssl pkcs12 -export -legacy -passout pass:tmp \
      -inkey "$work/key.pem" -in "$work/cert.pem" -out "$work/id.p12" 2>/dev/null \
      || { rm -rf "$work"; return 1; }
    # -A: don't ask each time codesign uses the key
    security import "$work/id.p12" -k "$keychain" -P tmp -A -T /usr/bin/codesign >/dev/null \
      || { rm -rf "$work"; return 1; }
  fi
  security add-trusted-cert -r trustRoot -p codeSign -k "$keychain" "$work/cert.pem" \
    || { rm -rf "$work"; return 1; }
  rm -rf "$work"
}

if command -v codesign >/dev/null 2>&1; then
  if ! security find-identity -v -p codesigning 2>/dev/null | grep -qF "$sign_id" && [ -t 0 ]; then
    say "==> Creating a signing certificate (once per machine, so macOS keeps its permissions across reinstalls)" \
        "==> 署名用の証明書を作ります(このマシンで一度だけ。入れ直しても macOS の許可が消えないように)"
    say "    macOS will ask for your keychain password (normally the one you log in to this Mac with)" "    macOS がキーチェーンのパスワードを訊きます(ふつうは、この Mac にログインする時のパスワードです)"
    make_signing_identity || say "  Couldn't create it. Continuing without it" \
                                 "  作れませんでした。証明書なしで続けます"
  fi
  if security find-identity -v -p codesigning 2>/dev/null | grep -qF "$sign_id"; then
    codesign --force --sign "$sign_id" --identifier agentgw "$target" 2>/dev/null \
      || say "  Couldn't sign the binary (continuing)" "  署名できませんでした(続けます)"
  else
    codesign --force --sign - "$target" 2>/dev/null \
      || say "  Couldn't sign the binary (continuing)" "  署名できませんでした(続けます)"
    say "  Signed without a certificate: macOS may ask for permissions again after each update" \
        "  証明書なしで署名しました。更新のたびに、macOS が許可を訊き直すことがあります"
  fi
fi

# ── Prerequisites ─────────────────────────────────────────────────────────
# Agents are TUIs inside tmux; without tmux none of them can run
say "==> Checking tmux" "==> tmux を確かめます"
if tmux_bin="$(which_bin tmux)"; then
  say "  found ($tmux_bin)" "  あります ($tmux_bin)"
else
  say "  not found — installing it" "  ありません。入れます"
  sudo_if() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }
  if   command -v apt-get >/dev/null; then sudo_if apt-get update && sudo_if apt-get install -y tmux
  elif command -v dnf     >/dev/null; then sudo_if dnf install -y tmux
  elif command -v pacman  >/dev/null; then sudo_if pacman -S --noconfirm tmux
  elif command -v brew    >/dev/null; then brew install tmux
  else
    say "No package manager found. Install tmux yourself, then run this again." \
        "パッケージマネージャが見つかりません。tmux を手で入れてから、もう一度実行してください。" >&2
    exit 1
  fi
fi

# claude is installed only after asking (Anthropic's own installer). Signing in happens later, from
# Slack. **Put the directory it was found in at the front of PATH:** `install` bakes the current PATH
# into the service definition (Environment=PATH=… in src/service.rs), so otherwise agentgw would run
# but fail to start any agent.
say "==> Checking Claude Code" "==> Claude Code を確かめます"
claude_bin="$(which_bin claude || true)"
if [ -z "$claude_bin" ] && [ -t 0 ]; then
  say "  not found — agentgw needs it to do any work." "  ありません。agentgw が働くには Claude Code が要ります。"
  say "  Install it now with Anthropic's installer (https://claude.ai/install.sh)? [Y/n] " \
      "  Anthropic の公式のインストーラ(https://claude.ai/install.sh)で、今入れますか? [Y/n] " | tr -d '\n'
  read -r answer || answer=n
  case "$answer" in
    ""|[Yy]*)
      if curl -fsSL https://claude.ai/install.sh | bash; then
        claude_bin="$(which_bin claude || true)"
      fi
      ;;
  esac
fi
if [ -n "$claude_bin" ]; then
  say "  found ($claude_bin)" "  あります ($claude_bin)"
  PATH="$(dirname "$claude_bin"):$PATH"
  export PATH
else
  say "  ! Claude Code is not installed. You can go on, but the bot can't answer until it is." \
      "  ! Claude Code が入っていません。先へは進めますが、入れるまでボットは答えられません。" >&2
  say "    Install it (https://claude.com/claude-code), then run this installer again." \
      "    Claude Code(https://claude.com/claude-code)を入れてから、このインストールをもう一度実行してください。" >&2
fi

say "==> Setting up this machine" "==> このマシンを設定します"
# **Never through a pipe**: it asks questions, and a question has no line break at its end, so a filter
# would hold it back until it is answered. We restart right after, so skip its restart hint
"$target" install --no-restart-hint

say "==> Starting agentgw" "==> agentgw を起動します"
# **Check whether it's already installed first.** Starting unconditionally makes launchd
# print an unreadable `Bootstrap failed: 5: Input/output error` for an already loaded service
if "$target" status >/dev/null 2>&1; then
  "$target" restart
else
  "$target" start
fi

# Right after a restart, machines haven't reconnected yet and status shows none
# ponytail: fixed 3 seconds
sleep 3

running=yes
st="$("$target" status 2>/dev/null)" || running=no

# ── Next step ─────────────────────────────────────────────────────────────
# status speaks the configured language: "Role: gateway …" / "役割: ゲートウェイ …"
show_status() {
  echo
  say "==> Status of this machine" "==> このマシンの状態"
  # Indent status by two to sit under the heading (keep blank lines as they are)
  printf '%s\n' "$st" | sed 's/^./  &/'
}
role="$(printf '%s\n' "$st" | sed -n -e 's/^Role: //p' -e 's/^役割: //p' | head -n 1)"
case "${role}" in
  gateway*|ゲートウェイ*)
    if [ "$running" = no ]; then
      show_status
      say "agentgw did not start. The reason is at the end of $state_dir/logs/service.err.log" \
          "agentgw が起動しませんでした。理由は $state_dir/logs/service.err.log の最後にあります。" >&2
      exit 1
    fi
    say "  ✓ running" "  ✓ 動いています"
    # Becoming the owner is a sign-in to Claude, which Claude Code does: without it the steps in Slack fail
    if [ -z "$claude_bin" ]; then
      echo
      say "One thing is missing: Claude Code. Without it, the steps in Slack don't work yet." \
          "あと1つ、Claude Code が足りません。これが無いと、Slack での残りの手順ができません。"
      say "  1. Install it: https://claude.com/claude-code" "  1. 入れる: https://claude.com/claude-code"
      say "  2. Run this installer again. It keeps your tokens and goes on with the steps in Slack." \
          "  2. このインストールをもう一度実行する。トークンはそのままで、Slack での手順に進みます。"
      exit 0
    fi
    # How to finish in Slack; waits for it when someone is at the terminal
    "$target" next-steps
    ;;
  machine*|マシン*)
    show_status
    echo
    say "This machine works for a gateway. To hand it a Slack channel, type \`route <name>:<path>\` in that channel." \
        "このマシンはゲートウェイの下で動きます。Slack のチャンネルを任せるには、そのチャンネルで \`route <名前>:<パス>\` と打ってください。"
    ;;
  *) show_status ;;
esac
exit 0
}
