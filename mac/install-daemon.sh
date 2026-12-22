#!/bin/sh
# Build the app and schedule one admin-level job that loads several Mac users.
# Run it as an admin, not with sudo: it asks for the password when it needs it.
# Usage: mac/install-daemon.sh PROJECT_ID USER [USER...]
# To change the users, run it again with the full list.
set -eu
usage="usage: mac/install-daemon.sh PROJECT_ID USER [USER...]"
project=${1:?$usage}
shift
[ $# -gt 0 ] || { echo "$usage" >&2; exit 1; }
[ "$(id -u)" -ne 0 ] || { echo "run this as an admin user, without sudo" >&2; exit 1; }

old=com.dehsu.messages-to-bigquery
label=com.dehsu.messages-to-bigquery-daemon
root="/Library/Application Support/messages-to-bigquery"
app="$root/messages-to-bigquery"
key="$root/key.json"
plist="/Library/LaunchDaemons/$label.plist"
log=/Library/Logs/messages-to-bigquery.log
cd "$(dirname "$0")/.."

for user in "$@"; do
    case $user in *[!A-Za-z0-9._-]*) echo "unsupported user name: $user" >&2; exit 1 ;; esac
    home=$(dscl . -read "/Users/$user" NFSHomeDirectory | sed 's/^NFSHomeDirectory: //')
    [ -n "$home" ] || { echo "no Mac user named $user" >&2; exit 1; }
    # The single-user job would mark the other users' rows as gone from the Mac.
    if sudo test -e "$home/Library/LaunchAgents/$old.plist"; then
        echo "$user still has the single-user job. While logged in as $user, run:" >&2
        echo "  launchctl bootout gui/\$(id -u)/$old; rm ~/Library/LaunchAgents/$old.plist" >&2
        exit 1
    fi
done

# The job runs Python as root, so no other user may be able to change it.
python=$(/usr/bin/python3 -I -c 'import os, sys; print(os.path.realpath(sys.executable))')
[ "$(stat -f %u "$python")" -eq 0 ] || { echo "$python does not belong to root" >&2; exit 1; }

PATH=/opt/homebrew/bin:$HOME/.cargo/bin:$PATH cargo build --release --locked

# Everything the job runs or reads belongs to root, so no user can change it.
sudo install -d -o root -g wheel -m 755 "$root"
# macOS ties file access to the exact build, so only replace a changed one.
if sudo cmp -s target/release/messages-to-bigquery "$app"; then
    echo "app unchanged"
else
    sudo install -o root -g wheel -m 700 target/release/messages-to-bigquery "$app"
    echo "app installed: give $app Full Disk Access in System Settings > Privacy & Security"
fi
# Messages are read as the user they belong to, so users must be able to run this copy.
sudo install -o root -g wheel -m 755 target/release/messages-to-bigquery "$root/decoder"
sudo touch "$log"
sudo chown root:wheel "$log"
sudo chmod 600 "$log"

draft=$(mktemp)
trap 'rm -f "$draft"' EXIT
sed -e "s|@PROJECT@|$project|g" -e "s|@LABEL@|$label|g" -e "s|@APP@|$app|g" \
    -e "s|@KEY@|$key|g" -e "s|@LOG@|$log|g" mac/daemon.plist > "$draft"
for user in "$@"; do
    plutil -insert ProgramArguments -string --user -append "$draft"
    plutil -insert ProgramArguments -string "$user" -append "$draft"
done
plutil -lint "$draft"
sudo install -o root -g wheel -m 644 "$draft" "$plist"

if ! sudo test -e "$key"; then
    echo "add the key: sudo install -o root -g wheel -m 600 KEY.json \"$key\""
fi
echo "start or restart the schedule with:"
echo "  sudo launchctl bootout system/$label 2>/dev/null; sudo launchctl bootstrap system $plist"
