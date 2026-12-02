#!/usr/bin/env bash
# perch node: lets the perch boss start workers on this device. Served by the dashboard at
# /node.sh (perch-web reads this file and fills in __PERCH_NODE_KEY__, the boss's public node key,
# and __PERCH_NODE_FROM__, the boss's Tailscale IP); run it on the device as yourself:
#   curl -fsSL https://<boss>/node.sh | bash
# It installs a user-level sshd (systemd user unit perch-node) that listens only on this device's
# Tailscale IP, accepts only the boss's node key from the boss's Tailscale IP, and nothing else.
# Turn it on and off with `perch-node on|off|status`. No root needed; the one root step (opening
# the port on tailscale0 in the firewall, if there is one) is printed at the end.
# Overrides (tests): PERCH_NODE_HOME PERCH_NODE_PORT PERCH_NODE_LISTEN PERCH_NODE_FROM PERCH_NODE_UNIT
# PERCH_NODE_BIN PERCH_NODE_UNIT_DIR PERCH_NODE_TMUX.
set -euo pipefail

KEY='__PERCH_NODE_KEY__'
FROM=${PERCH_NODE_FROM:-'__PERCH_NODE_FROM__'}
NH=${PERCH_NODE_HOME:-$HOME/.perch}
PORT=${PERCH_NODE_PORT:-4322}
UNIT=${PERCH_NODE_UNIT:-perch-node}
BIN=${PERCH_NODE_BIN:-$HOME/.local/bin}
TMUX_SOCKET=${PERCH_NODE_TMUX:-perch}
UNIT_DIR=${PERCH_NODE_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}
ME=$(id -un)
# A unit dir under /run (tests) means a runtime-only unit: enabled with --runtime, gone at reboot.
RT=""; case "$UNIT_DIR" in /run/*) RT="--runtime" ;; esac
UID_=$(id -u)

die() { echo "perch node: $*" >&2; exit 1; }

case "$KEY" in ssh-ed25519\ *) ;; *) die "no boss key in this script; fetch it from the dashboard's /node.sh" ;; esac

# Requirements.
missing=()
# No bun any more: the boss copies its own `perch` binary to $NH/app/perch (rsync) and runs
# `perch remote ...` through $NH/node/exec.
for c in tmux pi rsync systemctl ssh-keygen; do command -v "$c" >/dev/null || missing+=("$c"); done
[ ${#missing[@]} -eq 0 ] || die "missing: ${missing[*]}"
systemctl --user show-environment >/dev/null 2>&1 || die "no systemd user manager (systemctl --user)"
# A profile path, not its /nix/store target: a store path is gone after the next update and GC.
SSHD=""
for c in /run/current-system/sw/bin/sshd /usr/bin/sshd /usr/sbin/sshd "$(command -v sshd 2>/dev/null || true)"; do
	[ -n "$c" ] && [ -x "$c" ] && { SSHD=$c; break; }
done
[ -n "$SSHD" ] || die "no sshd (OpenSSH server binary) found; install openssh"
case "$SSHD" in /nix/store/*) echo "warning: $SSHD is a temporary nix store path; install openssh into a profile, or the node breaks after a GC" >&2 ;; esac

# Listen only on this device's Tailscale IP: never on all addresses, never on the LAN.
if [ -z "${PERCH_NODE_LISTEN:-}" ]; then
	command -v tailscale >/dev/null || die "no tailscale"
	LISTEN=$(tailscale ip -4 2>/dev/null | head -1)
	[ -n "$LISTEN" ] || die "tailscale has no IPv4 here; is it up?"
else
	LISTEN=$PERCH_NODE_LISTEN
fi
case "$LISTEN" in
	100.*) o2=$(echo "$LISTEN" | cut -d. -f2); [ "$o2" -ge 64 ] && [ "$o2" -le 127 ] || die "$LISTEN is not a Tailscale address" ;;
	127.*) ;; # a fake node for tests
	*) die "$LISTEN is not a Tailscale address" ;;
esac

umask 077
mkdir -p "$NH/node" "$BIN" "$UNIT_DIR"
chmod 700 "$NH" "$NH/node"
[ -f "$NH/node/ssh_host_ed25519_key" ] || ssh-keygen -q -t ed25519 -N '' -C "perch-node@$(uname -n)" -f "$NH/node/ssh_host_ed25519_key"
printf 'from="%s",restrict,pty %s\n' "$FROM" "$KEY" >"$NH/node/authorized_keys"
cat >"$NH/node/sshd_config" <<EOF
# perch node: written by node.sh. Only the perch boss's key, only from the boss's address.
ListenAddress $LISTEN:$PORT
HostKey $NH/node/ssh_host_ed25519_key
PidFile none
AllowUsers $ME
AuthenticationMethods publickey
PubkeyAuthentication yes
AuthorizedKeysFile $NH/node/authorized_keys
AuthorizedPrincipalsFile none
AuthorizedKeysCommand none
PasswordAuthentication no
KbdInteractiveAuthentication no
HostbasedAuthentication no
PermitRootLogin no
PermitEmptyPasswords no
UsePAM no
PermitUserEnvironment no
PermitUserRC no
AllowAgentForwarding no
AllowTcpForwarding no
AllowStreamLocalForwarding no
GatewayPorts no
PermitTunnel no
X11Forwarding no
PermitTTY yes
PrintMotd no
ClientAliveInterval 15
ClientAliveCountMax 3
MaxAuthTries 2
LoginGraceTime 15
SetEnv XDG_RUNTIME_DIR=/run/user/$UID_
EOF

# What the boss's commands run with: this shell's PATH (pi, tmux, rsync), the node's perch
# home and its own tmux server, so workers never end up in your own tmux.
{
	printf 'export PATH=%q\n' "$PATH"
	printf 'export LANG=%q\n' "${LANG:-C.UTF-8}" # without a UTF-8 locale tmux mangles its format output
	printf 'export PERCH_HOME=%q\n' "$NH"
	printf 'export PERCH_TMUX_SOCKET=%q\n' "$TMUX_SOCKET"
	printf 'export XDG_RUNTIME_DIR=/run/user/%s\n' "$UID_"
	printf 'export PERCH_NODE=1\n'
} >"$NH/node/env"

cat >"$BIN/$UNIT" <<EOF
#!/usr/bin/env bash
# perch node control (written by node.sh): on | off [--stop] | status
set -euo pipefail
case "\${1:-status}" in
	on) systemctl --user enable $RT --now $UNIT.service && echo "perch node on: the boss can start workers here" ;;
	off)
		systemctl --user disable $RT --now $UNIT.service
		echo "perch node off: nothing listens; running workers keep running and resync when it is on again"
		if [ "\${2:-}" = --stop ]; then . $NH/node/env; tmux -L "\$PERCH_TMUX_SOCKET" kill-server 2>/dev/null && echo "ended the node's workers" || true; fi ;;
	status)
		state=\$(systemctl --user is-active $UNIT.service || true)
		echo "perch node: \$state (port $PORT on $LISTEN)"
		. $NH/node/env
		tmux -L "\$PERCH_TMUX_SOCKET" list-sessions -F '  worker #{session_name}' 2>/dev/null || echo "  no workers" ;;
	exec) shift; exec $NH/node/exec "\$@" ;;
	*) echo "usage: $UNIT on | off [--stop] | status" >&2; exit 2 ;;
esac
EOF
chmod 755 "$BIN/$UNIT"

# The one entry point the boss's machine uses: every command it runs here goes through this.
cat >"$NH/node/exec" <<EOF
#!/usr/bin/env bash
. $NH/node/env
exec "\$@"
EOF
chmod 700 "$NH/node/exec"

cat >"$UNIT_DIR/$UNIT.service" <<EOF
[Unit]
Description=perch node: user sshd for the perch boss ($LISTEN:$PORT)
After=network-online.target

[Service]
ExecStart=$SSHD -D -e -f $NH/node/sshd_config
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
EOF
"$SSHD" -t -f "$NH/node/sshd_config" || die "sshd rejects the config"
systemctl --user daemon-reload
systemctl --user enable $RT --now "$UNIT.service" >/dev/null 2>&1
systemctl --user restart "$UNIT.service"

FP=$(ssh-keygen -lf "$NH/node/ssh_host_ed25519_key.pub" | awk '{print $2}')
BOSS_FP=$(printf '%s\n' "$KEY" | ssh-keygen -lf - | awk '{print $2}')
echo "perch node installed: $BIN/$UNIT on|off|status (unit $UNIT, $LISTEN:$PORT)"
echo "  this node's host key: $FP"
echo "  boss key accepted:    $BOSS_FP (from $FROM only)"
if [ -e /etc/NIXOS ]; then
	echo
	echo "Root step (NixOS firewall), unless done already: add to your configuration and rebuild:"
	echo "  networking.firewall.interfaces.tailscale0.allowedTCPPorts = [ $PORT ];"
elif systemctl is-active -q firewalld 2>/dev/null || { command -v ufw >/dev/null && ufw status 2>/dev/null | grep -q active; }; then
	echo
	echo "A firewall runs here: allow TCP $PORT on tailscale0 only."
fi
echo
echo "Then on the boss's machine:"
echo "  perch node add $(uname -n | cut -d. -f1) $ME@$LISTEN --port $PORT --fingerprint $FP"
