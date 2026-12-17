# Read-only snapshot of a host for the before/after comparison of scripts/hosts/asp-hosts.sh (run as root over
# ssh: bash -s < snapshot.sh). Changes nothing. The first four lines (time, load) are left out of comparisons.
set +e
export LC_ALL=C
echo "## host"; hostname; date -u +%FT%TZ; cat /proc/loadavg
echo "## services-running (unit, main PID, started at: a restart shows here)"
for u in $(systemctl list-units --type=service --state=running --no-legend --plain | awk '{print $1}' | sort); do
  echo "$u $(systemctl show -p MainPID --value "$u") $(systemctl show -p ActiveEnterTimestampMonotonic --value "$u")"; done
echo "## units"; systemctl list-units --all --no-legend --plain | awk '{print $1, $3, $4}' | grep -v -E '^(session-|user@|user-runtime|run-)' | sort
echo "## unit-files"; systemctl list-unit-files --no-legend | awk '{print $1, $2}' | sort
echo "## failed"; systemctl --failed --no-legend --plain
echo "## listening"; ss -Htlnu | awk '{print $1, $5}' | sort -u
echo "## users"; getent passwd | sort
echo "## groups"; getent group | sort
echo "## cron"; md5sum /etc/crontab 2>/dev/null; ls -la --time-style=+%F_%T /etc/cron.d /etc/cron.daily /etc/cron.hourly /etc/cron.weekly 2>/dev/null
for f in /var/spool/cron/crontabs/*; do [ -e "$f" ] && echo "$f $(md5sum < "$f")"; done
echo "## timers"; systemctl list-timers --all --no-legend | awk '{print $(NF-1), $NF}' | sort
echo "## disk"; df -PT -x tmpfs -x devtmpfs -x overlay | awk '{print $1, $2, $7, $6}'
echo "## opt"; ls -la --time-style=+%F_%T /opt
echo "## tmp"; ls -la --time-style=+%F_%T /tmp /var/tmp
echo "## systemd-units-on-disk"; find /etc/systemd/system /run/systemd/transient -maxdepth 2 2>/dev/null | sort
echo "## firewall"; command -v ufw >/dev/null && ufw status verbose
echo "nft $(nft -s list ruleset 2>/dev/null | md5sum)"
echo "iptables $(iptables-save 2>/dev/null | grep -v '^#' | sed 's/\[[0-9]*:[0-9]*\]//g' | md5sum)"
echo "## sysctl"; sysctl -a 2>/dev/null | grep -v -E 'random|_stat|inode-nr|inode-state|dentry|file-nr|ns_last_pid|perf_event|sched_|nr_|entropy|boot_id|uuid|timer_|count' | md5sum
echo "## ours"; id asptest 2>&1; ls -d /opt/asp-test 2>&1; systemctl list-units 'asptest-*' --all --no-legend --plain
