# Template: packaging/homebrew/render.sh fills in @VERSION@ and the checksums
# and the release workflow commits the result to keanuharrell/homebrew-tap.
cask "dispatcher" do
  version "@VERSION@"
  sha256 "@DMG_SHA256@"

  url "https://github.com/keanuharrell/dispatcher/releases/download/v#{version}/Dispatcher-#{version}-universal.dmg"
  name "Dispatcher"
  desc "AI-native, local-first HTTP workbench with a browser bridge"
  homepage "https://dispatche.rs/"

  livecheck do
    url :url
    strategy :github_latest
  end

  # The CLI-only formula keanuharrell/tap/dispatch also installs bin/dispatch;
  # Homebrew 7 casks can only declare conflicts with other casks, so brew
  # reports the clash when linking instead.

  app "Dispatcher.app"
  binary "#{appdir}/Dispatcher.app/Contents/MacOS/dispatch"

  # Stop the background daemon (it would otherwise exit on idle) before the
  # app, and the dispatch binary inside it, are removed.
  uninstall early_script: {
              executable:   "#{appdir}/Dispatcher.app/Contents/MacOS/dispatch",
              args:         ["daemon", "stop"],
              must_succeed: false,
            },
            quit:         "rs.dispatche.Dispatcher"

  # Secrets live in the login keychain (services "dispatcher:*"); remove them
  # with Keychain Access.
  zap trash: [
    "~/Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts/rs.dispatche.dispatcher.json",
    "~/Library/Application Support/Chromium/NativeMessagingHosts/rs.dispatche.dispatcher.json",
    "~/Library/Application Support/dispatcher",
    "~/Library/Application Support/Google/Chrome/NativeMessagingHosts/rs.dispatche.dispatcher.json",
    "~/Library/Application Support/Microsoft Edge/NativeMessagingHosts/rs.dispatche.dispatcher.json",
    "~/Library/Caches/rs.dispatche.Dispatcher",
    "~/Library/Preferences/rs.dispatche.Dispatcher.plist",
    "~/Library/Saved Application State/rs.dispatche.Dispatcher.savedState",
  ]
end
