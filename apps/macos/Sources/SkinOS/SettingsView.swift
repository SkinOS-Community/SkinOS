import AppKit
import SwiftUI

struct SettingsView: View {
    @ObservedObject var model: AppModel
    @EnvironmentObject private var updates: AppUpdates
    @State private var draft = ClientSettings()

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 25) {
                VStack(alignment: .leading, spacing: 9) {
                    Text("Settings")
                        .font(.system(size: 27, weight: .bold, design: .rounded)).tracking(-0.8)
                    Text("Library, downloads, and running Windows games on Mac.")
                        .font(.system(size: 12)).foregroundStyle(Theme.muted)
                }
                NotificationSettingsView(service: model.notifications, signedIn: model.account != nil)
                AppUpdateSettingsView(updates: updates, model: model)
                SettingsCard(title: "Library", symbol: "internaldrive") {
                    VStack(alignment: .leading, spacing: 12) {
                        Text("steamapps directory").font(.system(size: 12, weight: .medium))
                        HStack(spacing: 10) {
                            TextField("Path to steamapps", text: $draft.steamappsDirectory)
                                .textFieldStyle(.roundedBorder).font(.system(size: 11, design: .monospaced))
                            Button("Choose…", action: chooseLibrary)
                        }
                        Text("Games are stored in common inside this directory. Previously installed games will appear in your library.")
                            .font(.system(size: 11)).foregroundStyle(Theme.muted).fixedSize(horizontal: false, vertical: true)
                    }
                }
                SettingsCard(title: "Downloads", symbol: "arrow.down.circle") {
                    VStack(alignment: .leading, spacing: 13) {
                        HStack(alignment: .center, spacing: 18) {
                            VStack(alignment: .leading, spacing: 6) {
                                Text("Download Region").font(.system(size: 12, weight: .medium))
                                Text("Choose a Steam server region or let Steam pick automatically.")
                                    .font(.system(size: 11)).foregroundStyle(Theme.muted)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            Spacer(minLength: 0)
                            DownloadRegionPicker(selection: $draft.downloadRegionID, regions: model.downloadRegions)
                                .frame(width: 255)
                        }
                        Text("Changes apply after saving to new and resumed downloads. To switch the region for an active download, pause and resume it. If a region is unavailable, Steam fallback servers are used.")
                            .font(.system(size: 11)).foregroundStyle(Theme.muted)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                SettingsCard(title: "Windows Games", symbol: "desktopcomputer") {
                    VStack(alignment: .leading, spacing: 18) {
                        HStack(alignment: .top) {
                            VStack(alignment: .leading, spacing: 6) {
                                Text("Default CrossOver").font(.system(size: 12, weight: .medium))
                                Text("You can choose a different version for each game.")
                                    .font(.system(size: 11)).foregroundStyle(Theme.muted)
                            }
                            Spacer()
                            CrossOverPicker(selection: $draft.crossoverPath, installations: model.crossovers, inheritedLabel: "Automatic")
                                .frame(width: 245)
                        }
                        if model.crossovers.isEmpty {
                            Label("CrossOver not found. Install CrossOver or CrossOver Preview to run Windows games.", systemImage: "info.circle")
                                .font(.system(size: 11)).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
                        } else {
                            VStack(alignment: .leading, spacing: 8) {
                                ForEach(model.crossovers) { installation in
                                    HStack(spacing: 9) {
                                        Image(systemName: "checkmark.circle.fill").foregroundStyle(Theme.accent)
                                        Text(installation.label)
                                        Spacer()
                                        Text(installation.path).lineLimit(1).truncationMode(.middle).foregroundStyle(Theme.muted)
                                    }.font(.system(size: 11))
                                }
                            }
                        }
                        Divider().overlay(Theme.divider)
                        HStack {
                            VStack(alignment: .leading, spacing: 7) {
                                Text("NotProton").font(.system(size: 13, weight: .semibold))
                                Text("Built into the client · updates with SkinOS")
                                    .font(.system(size: 11)).foregroundStyle(Theme.muted)
                            }
                            Spacer()
                            Text(model.notProton.label).font(.system(size: 11, design: .monospaced)).foregroundStyle(Theme.accent)
                        }
                    }
                }
                HStack(spacing: 15) {
                    Button { model.saveSettings(draft) } label: {
                        HStack(spacing: 8) {
                            if model.isSavingSettings { ProgressView().controlSize(.small) }
                            Text("Save Settings").font(.system(size: 12, weight: .semibold))
                        }.padding(.horizontal, 18).padding(.vertical, 11)
                    }.buttonStyle(AccentButtonStyle())
                        .disabled(!model.coreReady || !model.settingsLoaded || model.isSavingSettings || draft.steamappsDirectory.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    Button("Rescan Installed Versions") { model.loadSettings() }
                        .buttonStyle(.plain).font(.system(size: 11)).foregroundStyle(Theme.muted)
                    Spacer()
                    if let notice = model.settingsNotice {
                        Label(notice, systemImage: "checkmark.circle").font(.system(size: 11)).foregroundStyle(Theme.accent)
                    }
                }
            }.padding(30).frame(maxWidth: 900, alignment: .leading)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .onAppear { draft = model.settings }
        .onChange(of: model.settings) { _, settings in draft = settings }
    }

    private func chooseLibrary() {
        let panel = NSOpenPanel()
        panel.title = "Select steamapps directory"
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.allowsMultipleSelection = false
        panel.directoryURL = URL(fileURLWithPath: draft.steamappsDirectory, isDirectory: true)
        panel.begin { response in
            if response == .OK, let url = panel.url { draft.steamappsDirectory = url.path }
        }
    }
}

struct GameSettingsView: View {
    @ObservedObject var model: AppModel
    let game: SteamGame
    @State private var draft = GameSettings()

    private var windowsSelected: Bool {
        if let installed = game.installedVersion { return installed == .windows }
        return game.supportsWindows
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 6) {
                    Text("GAME PROPERTIES").font(.system(size: 9, weight: .semibold)).tracking(1.4).foregroundStyle(Theme.muted)
                    Text(game.name).font(.system(size: 23, weight: .bold, design: .rounded)).lineLimit(2)
                }
                Spacer()
                Button { model.gameForSettings = nil } label: { Image(systemName: "xmark").font(.system(size: 12)) }
                    .buttonStyle(.plain).accessibilityLabel("Close game properties")
            }.padding(25)
            Divider().overlay(Theme.divider)
            ScrollView {
                VStack(alignment: .leading, spacing: 22) {
                    SettingsCard(title: "Launch", symbol: "play.circle") {
                        VStack(alignment: .leading, spacing: 16) {
                            HStack {
                                Text(game.isInstalled ? "Installed version" : "Game version").font(.system(size: 12))
                                Spacer()
                                Text(game.installedVersion?.downloadLabel ?? (game.isInstalled ? "Detected from game files" : "Chosen during installation"))
                                    .font(.system(size: 12)).foregroundStyle(Theme.muted)
                            }
                            Text(game.isInstalled ? "Updates preserve the installed version. To switch platforms, uninstall the game and reinstall it." : "During installation, you can choose macOS or Windows if the game supports both.")
                                .font(.system(size: 10)).foregroundStyle(Theme.muted).fixedSize(horizontal: false, vertical: true)
                            VStack(alignment: .leading, spacing: 9) {
                                Text("Launch Options").font(.system(size: 12))
                                TextField("For example: -windowed", text: $draft.launchArguments)
                                    .textFieldStyle(.roundedBorder).font(.system(size: 12, design: .monospaced))
                                Text("Extra arguments for this game. Wrap paths containing spaces in quotes.")
                                    .font(.system(size: 10)).foregroundStyle(Theme.muted)
                            }
                        }
                    }
                    if windowsSelected {
                        SettingsCard(title: "CrossOver", symbol: "desktopcomputer") {
                            VStack(alignment: .leading, spacing: 18) {
                                HStack {
                                    Text("Application").font(.system(size: 12))
                                    Spacer()
                                    CrossOverPicker(selection: $draft.crossoverPath, installations: model.crossovers, inheritedLabel: "From SkinOS Settings")
                                        .frame(width: 225)
                                }
                                Text("Each CrossOver version has a separate prefix. On first switch, settings and saves are copied; afterward progress is stored separately.")
                                    .font(.system(size: 10)).foregroundStyle(Theme.muted)
                                    .fixedSize(horizontal: false, vertical: true)
                                HStack {
                                    Text("Graphics").font(.system(size: 12))
                                    Spacer()
                                    Picker("Graphics", selection: $draft.graphics) {
                                        Text("Automatic").tag("auto")
                                        Text("D3DMetal").tag("d3dmetal")
                                        Text("DXMT").tag("dxmt")
                                        Text("DXVK").tag("dxvk")
                                        Text("WineD3D").tag("wined3d")
                                    }.labelsHidden().frame(width: 225)
                                }
                                HStack {
                                    Text("Synchronization").font(.system(size: 12))
                                    Spacer()
                                    Picker("Synchronization", selection: $draft.sync) {
                                        Text("Automatic").tag("auto")
                                        Text("MSync").tag("msync")
                                        Text("Default (None)").tag("none")
                                    }.labelsHidden().frame(width: 225)
                                }
                                Toggle("High-Resolution Retina Mode", isOn: $draft.highResolution)
                                    .font(.system(size: 12)).toggleStyle(.switch).controlSize(.small)
                                Toggle("Steam Input · experimental", isOn: $draft.steamInput)
                                    .font(.system(size: 12)).toggleStyle(.switch).controlSize(.small)
                                    .help("Gamepad control via Steam Input for this game.")
                                if draft.steamInput {
                                    Text("Connect one controller before launching the game. Reconnecting the same controller model recovers automatically. Rumble support depends on the game and controller.")
                                        .font(.system(size: 10)).foregroundStyle(Theme.muted)
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                                if model.crossovers.isEmpty {
                                    Text("CrossOver or CrossOver Preview must be installed to launch.")
                                        .font(.system(size: 11)).foregroundStyle(.orange)
                                }
                            }
                        }
                    }
                    if windowsSelected && game.isInstalled {
                        SteamInputDiagnosticCard(model: model, game: game,
                            hasUnsavedChanges: draft != (model.gameSettings[game.id] ?? GameSettings()))
                    }
                    GameUninstallButton(model: model, game: game)
                    if let notice = model.gameSettingsNotice {
                        Label(notice, systemImage: "checkmark.circle").font(.system(size: 11)).foregroundStyle(Theme.accent)
                    }
                    if let error = model.errorMessage {
                        Text(error).font(.system(size: 11)).foregroundStyle(.orange).textSelection(.enabled)
                    }
                }.padding(25)
            }
            Divider().overlay(Theme.divider)
            HStack {
                Text("Applied on next launch").font(.system(size: 10)).foregroundStyle(Theme.muted)
                Spacer()
                Button { model.saveGameSettings(draft, for: game) } label: {
                    HStack(spacing: 8) {
                        if model.isSavingGameSettings || model.loadingGameSettings.contains(game.id) { ProgressView().controlSize(.small) }
                        Text("Save").font(.system(size: 12, weight: .semibold))
                    }.padding(.horizontal, 23).padding(.vertical, 11)
                }.buttonStyle(AccentButtonStyle())
                    .disabled(!model.coreReady || model.isSavingGameSettings || model.loadingGameSettings.contains(game.id))
            }.padding(25)
        }
        .frame(width: 610, height: windowsSelected ? 660 : 440)
        .background(Theme.background)
        .onAppear { draft = model.gameSettings[game.id] ?? GameSettings() }
        .onChange(of: model.gameSettings[game.id]) { _, value in if let value { draft = value } }
    }
}

struct CrossOverPicker: View {
    @Binding var selection: String
    let installations: [CrossOverInstallation]
    let inheritedLabel: String
    var body: some View {
        Picker("CrossOver", selection: $selection) {
            Text(inheritedLabel).tag("")
            ForEach(installations) { installation in Text(installation.label).tag(installation.path) }
            if !selection.isEmpty, !installations.contains(where: { $0.path == selection }) {
                Text("Unavailable: \(URL(fileURLWithPath: selection).deletingPathExtension().lastPathComponent)").tag(selection)
            }
        }.labelsHidden()
    }
}

struct SettingsCard<Content: View>: View {
    let title: String
    let symbol: String
    @ViewBuilder var content: () -> Content
    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            Label(title, systemImage: symbol).font(.system(size: 14, weight: .semibold)).foregroundStyle(Theme.accent)
            content()
        }.padding(22).frame(maxWidth: .infinity, alignment: .leading)
            .background(Theme.surface, in: RoundedRectangle(cornerRadius: 13))
    }
}
