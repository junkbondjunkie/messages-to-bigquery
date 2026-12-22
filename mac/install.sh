#!/bin/sh
# Build the app, copy it to ~/Applications, and write the daily schedule.
# Usage: mac/install.sh PROJECT_ID
set -eu
project=${1:?usage: mac/install.sh PROJECT_ID}
label=com.dehsu.messages-to-bigquery
cd "$(dirname "$0")/.."
PATH=/opt/homebrew/bin:$HOME/.cargo/bin:$PATH cargo build --release --locked

app="$HOME/Applications/messages-to-bigquery"
plist="$HOME/Library/LaunchAgents/$label.plist"
mkdir -p "$HOME/Applications" "$HOME/Library/LaunchAgents" "$HOME/Library/Logs"
# macOS ties file access to the exact build, so only replace a changed one.
if cmp -s target/release/messages-to-bigquery "$app"; then
    echo "app unchanged"
else
    install -m 755 target/release/messages-to-bigquery "$app"
    echo "app installed: add $app in System Settings > Privacy & Security, and choose the Messages and AddressBook folders"
fi
sed -e "s|@HOME@|$HOME|g" -e "s|@PROJECT@|$project|g" -e "s|@LABEL@|$label|g" \
    mac/schedule.plist > "$plist"
plutil -lint "$plist"
echo "start the schedule with: launchctl bootstrap gui/$(id -u) $plist"
