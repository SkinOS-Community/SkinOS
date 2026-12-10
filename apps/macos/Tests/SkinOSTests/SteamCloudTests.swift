import Foundation
import Testing
@testable import SkinOS

@MainActor
struct SteamCloudTests {
    @Test func cloudSettingsDefaultToEnabledAndSerializeExplicitChoice() {
        let clientDefaults = ClientSettings(json: ["steamapps_dir": "/tmp/steamapps"])
        #expect(clientDefaults.steamCloud == true)
        #expect(clientDefaults.payload["steam_cloud"] as? Bool == true)

        let clientDisabled = ClientSettings(json: ["steamapps_dir": "/tmp/steamapps", "steam_cloud": false])
        #expect(clientDisabled.steamCloud == false)
        #expect(clientDisabled.payload["steam_cloud"] as? Bool == false)

        let gameDefaults = GameSettings(json: ["graphics": "dxvk"])
        #expect(gameDefaults.steamCloud == true)
        #expect(gameDefaults.payload["steam_cloud"] as? Bool == true)

        let gameDisabled = GameSettings(json: ["steam_cloud": false])
        #expect(gameDisabled.steamCloud == false)
        #expect(gameDisabled.payload["steam_cloud"] as? Bool == false)
    }

    @Test func cloudSyncAndConflictEventsUpdateLaunchStateAndResolveCommand() {
        let model = AppModel()
        var sent: [(String, [String: Any])] = []
        model.commandSink = { command, payload in
            sent.append((command, payload))
            return "req-1"
        }

        let game = SteamGame(json: [
            "appid": 3948120,
            "name": "Scritchy Scratchy",
            "playtime_minutes": 0,
            "last_played": 0,
            "app_type": "game",
            "installdir": "ScritchyScratchy",
            "installed_dir": "/tmp/steamapps/common/3948120",
            "installed_platform": "macos",
            "macos_supported": true,
            "windows_supported": false,
            "linux_supported": false,
            "header_url": "",
            "launch_metadata_known": true,
            "launch": [],
        ])!

        model.receive([
            "id": "launch-1",
            "event": "launch_status",
            "payload": ["appid": 3948120, "state": "syncing"],
        ])
        #expect(model.launchPhases[3948120] == "syncing")
        #expect(model.launchIsActive(game))
        #expect(model.launchButtonTitle(game) == "Syncing Cloud…")

        model.receive([
            "id": "launch-1",
            "event": "cloud_conflict",
            "payload": [
                "appid": 3948120,
                "phase": "pre_launch",
                "server_timestamp": 1_796_430_700,
                "local_timestamp": 1_796_430_600,
            ],
        ])
        #expect(model.activeCloudConflict == CloudConflict(json: [
            "appid": 3948120,
            "phase": "pre_launch",
            "server_timestamp": 1_796_430_700,
            "local_timestamp": 1_796_430_600,
        ]))
        #expect(model.launchPhases[3948120] == "cloud_conflict")
        #expect(model.launchButtonTitle(game) == "Cloud Conflict…")

        model.resolveCloudConflict("cloud")
        #expect(model.activeCloudConflict == nil)
        #expect(model.launchPhases[3948120] == "syncing")
        #expect(sent.last?.0 == "resolve_cloud_conflict")
        #expect(sent.last?.1["appid"] as? Int == 3948120)
        #expect(sent.last?.1["choice"] as? String == "cloud")
    }
}
