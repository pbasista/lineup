#!/bin/sh
# Install only the files in an already verified local release archive.
set -eu
export LC_ALL=C

die() { printf '%s\n' "$*" >&2; exit 1; }
usage() { echo 'Usage: install.sh [--lan PRIVATE-IPV4 | --destdir STAGING-DIR]' >&2; exit 2; }

private_ipv4() {
    case "$1" in ''|*[!0-9.]*) return 1 ;; esac
    printf '%s\n' "$1" | awk -F. '
        NF != 4 { exit 1 }
        { for (i = 1; i <= 4; i++) if ($i !~ /^(0|[1-9][0-9]?[0-9]?)$/ || $i > 255) exit 1 }
        !($1 == 10 || ($1 == 172 && $2 >= 16 && $2 <= 31) || ($1 == 192 && $2 == 168)) { exit 1 }
    '
}

dest=
lan=
case "$#:${1:-}" in
    0:) ;;
    2:--lan)
        private_ipv4 "$2" || die 'Give --lan a private IPv4 address without a port, e.g. 192.168.1.20.'
        lan=$2
        ;;
    2:--destdir)
        [ -n "$2" ] || usage
        dest=$(realpath -m -- "$2")
        [ "$dest" != / ] || { echo 'Staging directory must not resolve to the live root.' >&2; exit 2; }
        ;;
    *) usage ;;
esac
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -z "$dest" ]; then
    [ "$(id -u)" = 0 ] || die 'Run with sudo, or stage with --destdir.'
    [ -d /run/systemd/system ] || die 'Use a running systemd system, or stage with --destdir.'
    marker=$(cat "$here/architecture") || die 'Missing LineUp architecture marker.'
    case "$(uname -m):$marker" in
        x86_64:x86_64|aarch64:aarch64|arm64:aarch64) ;;
        armv7l:armv7|armv8l:armv7|aarch64:armv7|arm64:armv7) ;;
        *) [ "$marker" = native ] || die 'Download the release archive for this system’s architecture.' ;;
    esac
    # A native build or an ARM32 release under a 64-bit kernel still has to run here.
    "$here/usr/bin/lineup" --version >/dev/null ||
        die 'This LineUp binary cannot run here. Check the archive and Linux userspace architecture.'
    for tool in mpv ffmpeg ffprobe systemctl systemd-sysusers; do
        command -v "$tool" >/dev/null || die "Install $tool with your distribution’s package manager first."
    done
    ffmpeg_version=$(ffmpeg -version) || die 'FFmpeg could not run. Check your FFmpeg installation.'
    printf '%s\n' "$ffmpeg_version" | awk '
        NR == 1 && $1 == "ffmpeg" && $2 == "version" {
            release = $3
            sub(/^n/, "", release)
            if (release ~ /^[0-9]/) {
                split(release, version, ".")
                if (version[1] + 0 < 6 || (version[1] + 0 == 6 && version[2] + 0 < 1)) exit 1
            }
        }
    ' || die 'Install FFmpeg 6.1 or later with your distribution’s package manager.'

    conf=/etc/lineup/lineup.conf
    address=127.0.0.1
    saved=
    if [ -e "$conf" ] || [ -L "$conf" ]; then
        address=
        # Recognize the one-line file this installer writes. Never source an
        # environment file or rewrite one whose contents we do not manage.
        if [ -f "$conf" ] && IFS= read -r setting < "$conf"; then
            case "$setting" in
                LINEUP_LISTEN=*:8080)
                    ip=${setting#LINEUP_LISTEN=}
                    ip=${ip%:8080}
                    if private_ipv4 "$ip" && printf '%s\n' "$setting" | cmp -s -- "$conf" -; then
                        saved=$ip
                        address=$ip
                    fi
                    ;;
            esac
        fi
        if [ -n "$lan" ] && [ "$saved" != "$lan" ]; then
            die "$conf already exists. Set LINEUP_LISTEN=$lan:8080 there yourself, then install without --lan."
        fi
    fi

    unit=$(systemctl show -p LoadState -p FragmentPath -p DropInPaths -p MainPID lineup.service) ||
        die 'Could not reach systemd. Install on the running host, or use --destdir.'
    timer=$(systemctl show -p LoadState lineup-update.timer) || die 'Could not check the LineUp update timer.'
    case "$unit:$timer" in
        *LoadState=masked*) die 'A LineUp service or timer is masked. Review systemctl cat lineup.service lineup-update.timer before installing.' ;;
        *LoadState=error*|*LoadState=bad-setting*) die 'Systemd could not load the LineUp configuration. Check systemctl status lineup.service lineup-update.timer.' ;;
    esac
    fragment=$(printf '%s\n' "$unit" | sed -n 's/^FragmentPath=//p')
    dropins=$(printf '%s\n' "$unit" | sed -n 's/^DropInPaths=//p')
    pid=$(printf '%s\n' "$unit" | sed -n 's/^MainPID=//p')
    # Distribution-wide service defaults are common; recognize local
    # policy and overrides specific to LineUp without editing any of them.
    overridden=
    if [ -n "$fragment" ] && [ "$(realpath -m -- "$fragment")" != "$(realpath -m -- /usr/lib/systemd/system/lineup.service)" ]; then
        overridden=yes
    fi
    case "$dropins" in
        *"/lineup.service.d/"*|*"/etc/systemd/"*|*"/run/systemd/"*) overridden=yes ;;
    esac
    # Also see overrides added on disk since the last daemon-reload.
    for dir in /etc/systemd/system /run/systemd/system /usr/local/lib/systemd/system /usr/lib/systemd/system; do
        for override in "$dir"/lineup.service.d/*.conf; do
            if [ -e "$override" ] || [ -L "$override" ]; then overridden=yes; fi
        done
    done
    for dir in /etc/systemd/system /run/systemd/system /usr/local/lib/systemd/system; do
        if [ -e "$dir/lineup.service" ] || [ -L "$dir/lineup.service" ]; then overridden=yes; fi
        for override in "$dir"/service.d/*.conf; do
            if [ -e "$override" ] || [ -L "$override" ]; then overridden=yes; fi
        done
    done
    if [ -n "$overridden" ]; then
        [ -z "$lan" ] ||
            die 'LineUp has a systemd override. Review it with systemctl cat lineup.service, configure the address there, and install without --lan.'
        address=
    fi

    if [ -n "$lan" ]; then
        command -v ip >/dev/null || die 'Install iproute2 (the ip command) to check the LAN address.'
        addresses=$(ip -o -4 addr show up) || die 'Could not check the player’s IPv4 addresses with ip.'
        printf '%s\n' "$addresses" | awk -v ip="$lan" '
            $2 != "lo" && $3 == "inet" { split($4, address, "/"); if (address[1] == ip) found = 1 }
            END { exit !found }
        ' || die "$lan is not assigned to an active network interface. Check ip -4 addr and use the player’s LAN address."
        address=$lan
    fi
    if [ -n "$address" ]; then
        command -v ss >/dev/null || die 'Install iproute2 (the ss command) to check TCP port 8080.'
        listeners=$(ss -H -ltnpe 'sport = :8080') || die 'Could not check TCP port 8080 with ss.'
        printf '%s\n' "$listeners" | awk -v ip="$address" -v pid="$pid" '
            NF >= 4 {
                # Some ss versions omit State when filtering to listeners.
                endpoint = ($1 == "LISTEN" ? $4 : $3)
                sub(/%[^:]+:8080$/, ":8080", endpoint)
                if (endpoint == ip ":8080" || endpoint == "[::ffff:" ip "]:8080" ||
                    endpoint == "0.0.0.0:8080" ||
                    ((endpoint == "*:8080" || endpoint == "[::]:8080") && $0 !~ /v6only:1([[:space:]]|$)/)) {
                    if (pid == "" || pid == 0 || !index($0, ",pid=" pid ",")) busy = 1
                }
            }
            END { exit busy }
        ' || die "TCP $address:8080 is already in use. Stop the other player or service, then retry."
    fi

    if [ -n "$lan" ] && [ -z "$saved" ]; then
        mkdir -p -- /etc/lineup
        tmp=$(mktemp /etc/lineup/.lineup.conf.XXXXXX)
        trap 'rm -f -- "$tmp"' EXIT
        trap 'exit 1' HUP INT TERM
        printf 'LINEUP_LISTEN=%s:8080\n' "$lan" > "$tmp"
        chmod 0644 "$tmp"
        ln -T -- "$tmp" "$conf" || die "Could not create $conf without replacing it. Review the file and retry."
        rm -f -- "$tmp"
        trap - EXIT HUP INT TERM
    fi
fi
for path in usr/lib/systemd/system/lineup.service usr/lib/systemd/system/lineup-update.service \
    usr/lib/systemd/system/lineup-update.timer usr/lib/systemd/user/lineup-desktop.service \
    usr/lib/sysusers.d/lineup.conf usr/lib/udev/rules.d/70-lineup-cec.rules \
    usr/share/lineup/lineup.dnssd usr/share/lineup/lineup.svg; do
    install -Dm644 "$here/$path" "$dest/$path"
done
for doc in "$here"/usr/share/doc/lineup/* "$here"/usr/share/doc/lineup/screenshots/*; do
    [ -f "$doc" ] || continue
    install -Dm644 "$doc" "$dest/${doc#"$here"/}"
done
install -Dm755 "$here/usr/bin/lineup" "$dest/usr/bin/lineup"
if [ -z "$dest" ]; then
    systemd-sysusers lineup.conf || die 'Could not create the LineUp accounts. Check the systemd-sysusers error above.'
    if [ -S /run/udev/control ]; then
        if ! udevadm control --reload-rules ||
            ! udevadm trigger --action=change --subsystem-match=cec --settle; then
            echo 'Could not refresh CEC permissions. Reconnect the adapter or reboot before using CEC.' >&2
        fi
    fi
    systemctl daemon-reload
    # Use the service account, not root. Never compete with a running player
    # for the codec, or misreport an administrator's custom unit environment.
    if [ -n "$overridden" ] || systemctl is-active --quiet lineup.service; then
        echo 'Kept the current player configuration. Check playback in Hardware → Test playback.'
    elif ! systemd-run --quiet --wait --pipe --collect \
        -p User=lineup -p Group=lineup -p 'SupplementaryGroups=audio video render' \
        -p 'EnvironmentFile=-/etc/lineup/lineup.conf' -p NoNewPrivileges=yes \
        -p Environment=STATE_DIRECTORY=/var/lib/lineup \
        -p ProtectHome=yes -p PrivateTmp=yes -p RuntimeMaxSec=20s \
        /usr/bin/lineup --verify-playback; then
        echo 'Playback check unavailable. Use Hardware → Test playback with the TV on.' >&2
    fi
    if ! systemctl try-restart lineup.service lineup-update.timer ||
        ! systemctl enable --now lineup.service lineup-update.timer; then
        die 'Could not start LineUp or its updater. Check sudo journalctl -u lineup.service -u lineup-update.timer -n 40 --no-pager.'
    fi
    case "$address" in
        '') echo 'LineUp kept your configuration. Find the controller address with sudo journalctl -u lineup.service -n 30 --no-pager.' ;;
        127.0.0.1) echo 'Open http://127.0.0.1:8080 on the player.' ;;
        *)
            printf 'Open http://%s:8080 from a phone or computer on the trusted LAN.\n' "$address"
            echo 'Anyone who can reach this address can control playback. The firewall was not changed.'
            ;;
    esac
fi
