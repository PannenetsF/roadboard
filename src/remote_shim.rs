//! The embedded REMOTE reporting shim (POSIX sh) and its content-addressed
//! identity. The remote host never receives a Rust binary or a roadboard
//! daemon: only this one small shell program is provisioned under the remote
//! XDG state dir. It implements the same two verbs the agent skill teaches
//! (`roadboard comment`, `roadboard done`) by appending NDJSON frames to a
//! per-node spool that the Mac daemon drains over ssh.
//!
//! The frame bytes here are FROZEN (see docs/REMOTE-CONTRACT.md §3): the
//! daemon-side parser in [`crate::remote`] must match exactly. Bump
//! [`SHIM_VERSION`] and update the parser together whenever the script
//! changes.

use sha2::{Digest, Sha256};

/// Bumped on any shim change; part of the content-addressed install path.
pub const SHIM_VERSION: u32 = 3;

/// Max bytes per comment body / done summary (GRAFT G9).
pub const MAX_PAYLOAD: usize = 32 * 1024;

/// The shim program. Dash/bash compatible; coreutils + `od`; `flock` when
/// present, otherwise a mkdir spin-lock (so it also runs on flock-less macOS
/// in tests).
pub const SHIM_SH: &str = r#"#!/bin/sh
# roadboard remote reporting shim — generated, do not edit.
# Verbs: __version | comment [TEXT...] | done --outcome ok|fail [--summary S]
# Appends one NDJSON frame per invocation to $ROADBOARD_SPOOL/spool.ndjson.

RB_SHIM_VERSION=3

die() { printf 'roadboard-shim: %s\n' "$*" >&2; exit "${2:-2}"; }

valid_int() { case "$1" in '' | *[!0-9]*) return 1 ;; esac; return 0; }
valid_node() {
  case "$1" in r[0-9]*) ;; *) return 1 ;; esac
  case "$1" in *[!0-9r]*) return 1 ;; esac
  return 0
}
valid_hex() {
  # $1 = value, $2 = required length
  [ ${#1} -eq "$2" ] || return 1
  case "$1" in *[!0-9a-f]*) return 1 ;; esac
  return 0
}

# 16-hex nonce from /dev/urandom (od on linux/mac), time-seeded fallback.
mint_nonce() {
  n=$(od -An -tx1 -N8 /dev/urandom 2>/dev/null | tr -d ' \n\r')
  if valid_hex "$n" 16; then printf '%s' "$n"; return; fi
  n=$( { date +%s%N 2>/dev/null || date +%s; echo " $$ $RANDOM $ROADBOARD_RUN_ID"; } \
        | od -An -tx1 -N16 2>/dev/null | tr -d ' \n\r')
  if valid_hex "$n" 16; then printf '%s' "$n"; else printf '%016d' "$(date +%s)$$"; fi
}

b64() { printf '%s' "$1" | base64 | tr -d '\n\r'; }

byte_len() { printf '%s' "$1" | wc -c | tr -d ' \n\r'; }

# mkdir -p the spool, then take the append lock. The lock is ALWAYS the mkdir
# spin-lock (never flock): the Mac drain runs over a non-interactive ssh whose
# PATH differs from the pane PATH, so independently probing for flock could
# pick different lock objects on the two sides and lose mutual exclusion.
acquire() {
  [ -n "$ROADBOARD_SPOOL" ] || die "ROADBOARD_SPOOL not set (not a dispatched pane?)" 3
  mkdir -p "$ROADBOARD_SPOOL" || die "cannot mkdir spool $ROADBOARD_SPOOL" 4
  lockd="$ROADBOARD_SPOOL/lock.d"
  i=0
  until mkdir "$lockd" 2>/dev/null; do
    i=$((i + 1))
    if [ "$i" -ge 40 ]; then
      # Stale recovery: SIGKILL / power loss leaves lock.d behind and there is
      # no EXIT trap then. The critical section is millisecond-scale, so steal
      # a lock older than 30s whose recorded owner pid is dead. Mirrored by
      # the drain script — keep the two in sync.
      opid=; ots=
      [ -f "$lockd/owner" ] && { opid=$(sed -n 1p "$lockd/owner" 2>/dev/null); ots=$(sed -n 2p "$lockd/owner" 2>/dev/null); }
      case "$opid" in '' | *[!0-9]*) opid= ;; esac
      case "$ots" in '' | *[!0-9]*) ots= ;; esac
      now=$(date +%s)
      if [ -n "$ots" ] && [ $((now - ots)) -ge 30 ] && { [ -z "$opid" ] || ! kill -0 "$opid" 2>/dev/null; }; then
        rm -rf "$lockd"; i=0; continue
      fi
      die "cannot lock spool (mkdir)" 5
    fi
    sleep 0.05 2>/dev/null || sleep 1
  done
  printf '%s\n%s\n' "$$" "$(date +%s)" > "$lockd/owner"
  trap 'rm -rf "$lockd" 2>/dev/null' EXIT
}

# Append one frame. $1=verb, $2=body_b64 or '', $3=json tail. The tail is
# ALWAYS verb-specific and MUST be emitted even when its payload is empty:
# for a done it carries `"outcome":…` (a plain `done --outcome ok` has an
# empty summary, and dropping the tail would silently strip the outcome,
# which the daemon decodes as failure), and for a comment it carries
# `"body_b64":…` (an empty comment still needs the field to be well-formed).
append_frame() {
  verb=$1; body=$2; tail=$3
  seqf="$ROADBOARD_SPOOL/seq"
  n=0
  if [ -f "$seqf" ]; then
    n=$(cat "$seqf" 2>/dev/null)
    valid_int "$n" || n=0
  fi
  n=$((n + 1))
  printf '%s' "$n" > "$seqf" || die "cannot write seq" 5
  ts=$(date +%s)
  nonce=$(mint_nonce)
  valid_hex "$nonce" 16 || die "bad nonce" 5
  printf '{"v":1,"run":%s,"node":"%s","seq":%s,"nonce":"%s","ts":%s,"verb":"%s",%s"tok":"%s"}\n' \
    "$RUN" "$NODE" "$n" "$nonce" "$ts" "$verb" "$tail" "$TOKEN" \
    >> "$ROADBOARD_SPOOL/spool.ndjson" || die "cannot append spool" 5
}

verb=${1:-}
[ $# -gt 0 ] && shift || true

case "$verb" in
  __version)
    # Full content-addressed id, matching remote_shim::shim_id() (vN-<sha>).
    printf 'roadboard-shim v%s-%s\n' "$RB_SHIM_VERSION" "@SHIM_SHA16@"
    exit 0
    ;;
  comment)
    if [ $# -gt 0 ]; then
      body="$*"
    else
      # Read ALL of stdin. POSIX `read` returns non-zero at EOF even when it
      # just assigned a final line without a trailing newline — a bare
      # `|| body=""` would wipe that line and, being one read, drop every
      # later line (also silently bypassing the size cap). Preserve the
      # partial final line and accumulate every physical line, collapsing the
      # trailing newline so stdin and argv bodies are byte-comparable.
      body=""
      first=1
      while IFS= read -r line || [ -n "$line" ]; do
        if [ "$first" -eq 1 ]; then first=0; else body="$body
"; fi
        body="$body$line"
      done
    fi
    ;;
  done)
    outcome=""; summary=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --outcome) [ $# -ge 2 ] || die "missing --outcome value"; outcome=$2; shift 2 ;;
        --outcome=*) outcome=${1#--outcome=}; shift ;;
        --summary) [ $# -ge 2 ] || die "missing --summary value"; summary=$2; shift 2 ;;
        --summary=*) summary=${1#--summary=}; shift ;;
        *) die "unknown done argument: $1" ;;
      esac
    done
    case "$outcome" in ok | fail) ;; *) die "--outcome must be ok or fail" ;; esac
    body="$summary"
    ;;
  "") die "usage: roadboard {comment|done} (see the roadboard skill)" ;;
  *) die "unknown verb: $verb" ;;
esac

# Env guards (after __version so provisioning can probe without a pane env).
# A reused pane keeps its OLD ROADBOARD_RUN_ID/TOKEN in the environment, so the
# per-spool run.env (rewritten on every dispatch) is sourced FIRST; the
# RUN/NODE/TOKEN reads happen after it. It contains POSIX-quoted daemon-minted
# values only (r\d+ node, int run, 32-hex token).
[ -n "$ROADBOARD_SPOOL" ] && [ -f "$ROADBOARD_SPOOL/run.env" ] && \
  . "$ROADBOARD_SPOOL/run.env" 2>/dev/null || true
RUN=${ROADBOARD_RUN_ID:-}
NODE=${ROADBOARD_NODE_ID:-}
TOKEN=${ROADBOARD_TOKEN:-}
valid_int "$RUN" || die "invalid ROADBOARD_RUN_ID" 3
valid_node "$NODE" || die "invalid ROADBOARD_NODE_ID" 3
valid_hex "$TOKEN" 32 || die "invalid ROADBOARD_TOKEN" 3
[ "$(byte_len "$body")" -le "@MAXPAYLOAD@" ] || die "payload exceeds @MAXPAYLOAD@ bytes"

acquire

if [ "$verb" = "comment" ]; then
  if [ -n "$body" ]; then
    tail=$(printf '"body_b64":"%s",' "$(b64 "$body")")
  else
    # Empty comment: emit NO body field so the daemon drops the malformed frame
    # (it never posts a 0-length agent comment) instead of dropping outcome.
    tail=""
  fi
  append_frame comment "$(b64 "$body")" "$tail"
else
  # outcome is ALWAYS present, even with an empty summary (a bare
  # `done --outcome ok`); dropping it would be decoded by the daemon as fail.
  tail=$(printf '"outcome":"%s","summary_b64":"%s",' "$outcome" "$(b64 "$body")")
  append_frame done "$(b64 "$body")" "$tail"
fi
exit 0
"#;

/// Raw shim bytes with build-time placeholders substituted (`@SHIM_SHA16@`,
/// `@MAXPAYLOAD@`). The hash is computed over the FINAL rendered script, so we
/// render in two passes (first a provisional sha to fill the token, then the
/// hash is stable because it hashes the shipped bytes, not itself).
/// Render the shim with all placeholders resolved EXCEPT the self-referential
/// hash, which keeps its fixed 16-zero sentinel. This sentinel build is the
/// canonical artifact whose hash is the content-addressed shim id.
fn rendered_sentinel() -> String {
    SHIM_SH
        .replace("@MAXPAYLOAD@", &MAX_PAYLOAD.to_string())
        .replace("@SHIM_SHA16@", SENTINEL)
}

pub fn shim_bytes() -> Vec<u8> {
    // Identity = sha16 of the canonical sentinel build; ship that same body
    // with the sentinel replaced by the hash. shim_id() MUST use the same
    // canonical hash, or provisioning's __version check can never match.
    let body = rendered_sentinel();
    let sha = sha16(body.as_bytes());
    body.replace(SENTINEL, &sha).into_bytes()
}

const SENTINEL: &str = "0000000000000000";

/// First 16 hex chars of SHA-256.
pub fn sha16(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let d = h.finalize();
    let full: String = d.iter().map(|b| format!("{b:02x}")).collect();
    full[..16].to_string()
}

/// Content-addressed install id: `v<N>-<sha16>` — the exact string the shim
/// prints from `__version`.
pub fn shim_id() -> String {
    format!("v{SHIM_VERSION}-{}", sha16(rendered_sentinel().as_bytes()))
}

/// The agent skill text installed on the remote host. Identical verbs to the
/// local skill (transport is invisible to agents); we reuse the compiled-in
/// skill so the two never drift.
pub fn remote_skill_text() -> &'static str {
    crate::skill::SKILL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_stable() {
        let a = shim_id();
        let b = shim_id();
        assert_eq!(a, b);
        assert!(a.starts_with(&format!("v{SHIM_VERSION}-")));
    }

    #[test]
    fn placeholders_are_substituted() {
        let s = String::from_utf8(shim_bytes()).unwrap();
        assert!(!s.contains("@MAXPAYLOAD@"));
        assert!(!s.contains("@SHIM_SHA16@"));
        assert!(s.contains(&MAX_PAYLOAD.to_string()));
    }

    /// The hash embedded in the shipped bytes must be exactly the suffix of
    /// `shim_id()`; provisioning refuses any mismatch, so drift breaks every
    /// remote box. (End-to-end `__version` match is covered in remote_test.)
    #[test]
    fn shipped_hash_equals_shim_id_suffix() {
        let s = String::from_utf8(shim_bytes()).unwrap();
        let id = shim_id();
        let hash = id.split_once('-').unwrap().1;
        assert!(s.contains(hash));
        assert!(!s.contains(SENTINEL));
    }
}
