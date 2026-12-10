import SwiftUI

struct UninstallPlan: Equatable {
    let appID: Int
    let requestID: String
    let installDirectory: String
    let additionalInstallDirectories: [String]
    let partialDirectories: [String]
    let sharedAppIDs: [Int]
    let removeBytes: Int64
    let confirmationToken: String

    init?(json: [String: Any], requestID: String) {
        guard let appID = json["appid"] as? Int, let directory = json["install_dir"] as? String,
              let token = json["confirmation_token"] as? String, !token.isEmpty,
              let bytes = (json["remove_bytes"] as? NSNumber)?.int64Value, bytes >= 0 else { return nil }
        self.appID = appID; self.requestID = requestID; installDirectory = directory
        confirmationToken = token; removeBytes = bytes
        additionalInstallDirectories = json["additional_install_dirs"] as? [String] ?? []
        partialDirectories = json["partial_dirs"] as? [String] ?? []
        sharedAppIDs = json["shared_appids"] as? [Int] ?? []
    }

    var confirmationText: String {
        var paragraphs: [String] = []
        if sharedAppIDs.isEmpty {
            paragraphs.append("Game files, including mods and saves inside its folders, will be permanently deleted:\n" + ([installDirectory] + additionalInstallDirectories).joined(separator: "\n"))
        } else {
            paragraphs.append("The shared folder is needed by other games and will be kept. Only this game's installation record and unfinished download will be removed.")
            paragraphs.append("Shared folder kept:\n\(installDirectory)")
            if !additionalInstallDirectories.isEmpty {
                paragraphs.append("Old copies of the game, including files inside them, will also be permanently deleted:\n" + additionalInstallDirectories.joined(separator: "\n"))
            }
        }
        if !partialDirectories.isEmpty { paragraphs.append("Unfinished download will be deleted:\n" + partialDirectories.joined(separator: "\n")) }
        paragraphs.append("Size to be removed: \(GameDownload.bytes(removeBytes))")
        paragraphs.append("Saves outside the deleted folders and CrossOver environments will remain. You can reinstall the game from your library.")
        return paragraphs.joined(separator: "\n\n")
    }
}

@MainActor
extension AppModel {
    func canUninstall(_ game: SteamGame) -> Bool {
        game.isInstalled && games.contains(where: { $0.id == game.id && $0.installedDirectory == game.installedDirectory })
        && account != nil && coreReady && !launchIsActive(game)
        && downloads[game.id]?.isActive != true && !pendingEnqueueGames.contains(game.id)
        && !pendingDownloadControls.contains(game.id) && !uninstallingGames.contains(game.id)
        && !loadingUninstallPlans.contains(game.id)
    }

    @discardableResult
    func requestUninstallPlan(for game: SteamGame) -> String? {
        guard canUninstall(game) else { return nil }
        errorMessage = nil; uninstallNotices[game.id] = nil
        guard let id = send("get_uninstall_plan", payload: ["appid": game.id]) else { return nil }
        uninstallPlans.removeValue(forKey: game.id)
        uninstallPlanRequests[id] = game.id
        loadingUninstallPlans.insert(game.id)
        return id
    }

    func uninstall(_ game: SteamGame, plan: UninstallPlan) {
        guard canUninstall(game), plan.appID == game.id, uninstallPlans[game.id] == plan else { return }
        errorMessage = nil
        uninstallNotices[game.id] = nil
        if let id = send("uninstall_game", payload: ["appid": game.id, "confirmation_token": plan.confirmationToken]) {
            uninstallRequests[id] = game.id
            uninstallingGames.insert(game.id)
            uninstallPlans.removeValue(forKey: game.id)
        }
    }

    func receiveUninstall(_ event: String, payload: [String: Any], requestID: String?) -> Bool {
        guard let requestID else { return event == "game_uninstalled" || event == "uninstall_plan" }
        if event == "uninstall_plan" || (event == "error" && uninstallPlanRequests[requestID] != nil) {
            guard let appID = uninstallPlanRequests.removeValue(forKey: requestID) else { return true }
            loadingUninstallPlans.remove(appID)
            if event == "error" { errorMessage = payload["message"] as? String ?? "Failed to prepare game uninstall." }
            else if let plan = UninstallPlan(json: payload, requestID: requestID), plan.appID == appID {
                uninstallPlans[appID] = plan
            } else { errorMessage = "Could not verify the list of files to remove. Try preparing uninstall again." }
            return true
        }
        guard ["game_uninstalled", "operation_complete", "error"].contains(event),
              let appID = uninstallRequests[requestID] else { return event == "game_uninstalled" }
        if event == "game_uninstalled" {
            guard payload["appid"] as? Int == appID else {
                errorMessage = "Could not confirm removal of the selected game. Refresh your library."
                uninstallingGames.remove(appID)
                uninstallRequests.removeValue(forKey: requestID)
                return true
            }
            if let index = games.firstIndex(where: { $0.id == appID }) {
                games[index].installedDirectory = nil
                games[index].installedBuildID = nil
                games[index].installedSizeBytes = nil
                games[index].installedPlatform = nil
                games[index].updateAvailable = false
            }
            launchPhases.removeValue(forKey: appID)
            launchStates.removeValue(forKey: appID)
            uninstallNotices[appID] = payload["shared_directory_retained"] as? Bool == true
                ? "Game uninstalled. The shared folder was kept for other games."
                : "Game removed from this device"
        } else {
            uninstallingGames.remove(appID)
            uninstallRequests.removeValue(forKey: requestID)
            if event == "error" { errorMessage = payload["message"] as? String ?? "Failed to uninstall game from this device." }
        }
        return true
    }
}

struct GameUninstallButton: View {
    @ObservedObject var model: AppModel
    let game: SteamGame
    @State private var showingConfirmation = false
    @State private var requestedPlanID: String?
    @State private var confirmationPlan: UninstallPlan?
    private var currentGame: SteamGame { model.games.first { $0.id == game.id } ?? game }
    private var deleting: Bool { model.uninstallingGames.contains(game.id) }
    private var preparing: Bool { model.loadingUninstallPlans.contains(game.id) }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if currentGame.isInstalled {
                Button(role: .destructive) { requestedPlanID = model.requestUninstallPlan(for: currentGame) } label: {
                    HStack(spacing: 7) {
                        if deleting || preparing { ProgressView().controlSize(.mini) }
                        Label(deleting ? "Uninstalling…" : preparing ? "Preparing uninstall…" : "Uninstall", systemImage: "trash")
                    }.font(.system(size: 11))
                }.buttonStyle(.bordered).disabled(!model.canUninstall(currentGame))
                    .help(model.launchIsActive(currentGame) ? "Close the game first" : model.downloads[game.id]?.isActive == true ? "Remove the download from the queue first" : "Remove installed game files")
                    .alert("Uninstall \"\(currentGame.name)\"?", isPresented: $showingConfirmation) {
                        Button("Cancel", role: .cancel) { confirmationPlan = nil }
                        Button("Delete Permanently", role: .destructive) {
                            if let plan = confirmationPlan { model.uninstall(currentGame, plan: plan) }
                            confirmationPlan = nil
                        }
                    } message: {
                        Text(confirmationPlan?.confirmationText ?? "Could not retrieve the file list.")
                    }
            }
            if currentGame.isInstalled, model.downloads[game.id]?.isActive == true {
                Text("Remove the download from the queue first.").font(.system(size: 10)).foregroundStyle(Theme.muted)
            }
            if let notice = model.uninstallNotices[game.id] {
                Text(notice).font(.system(size: 10)).foregroundStyle(Theme.muted)
            }
        }.onChange(of: model.uninstallPlans[game.id]?.requestID) { _, id in
            guard let id, id == requestedPlanID, let plan = model.uninstallPlans[game.id] else { return }
            requestedPlanID = nil
            confirmationPlan = plan
            showingConfirmation = true
        }
    }
}
