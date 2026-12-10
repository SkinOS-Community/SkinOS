import AppKit
import SwiftUI

struct NotificationSettingsView: View {
    @ObservedObject var service: ClientNotifications
    let signedIn: Bool
    var body: some View {
        SettingsCard(title: "macOS Notifications", symbol: "bell.badge") {
            VStack(alignment: .leading, spacing: 18) {
                HStack(spacing: 12) {
                    Label(service.permission.label, systemImage: service.permission == .allowed ? "checkmark.circle.fill" : "bell.slash")
                        .font(.system(size: 12)).foregroundStyle(service.permission == .allowed ? Theme.accent : Theme.muted)
                    Spacer()
                    if service.permission == .unknown {
                        Button("Allow Notifications") { Task { await service.requestPermissionIfNeeded() } }
                            .disabled(service.requestingPermission)
                    } else {
                        Button("macOS Settings") { NSWorkspace.shared.open(URL(fileURLWithPath: "/System/Applications/System Settings.app")) }
                    }
                    Button { Task { await service.refreshPermission() } } label: { Image(systemName: "arrow.clockwise") }.help("Refresh permission status")
                }
                if service.permission == .allowed && (!service.systemAlertsEnabled || (service.preferences.sound && !service.systemSoundEnabled)) {
                    Text(!service.systemAlertsEnabled ? "Banners are disabled in macOS System Settings for SkinOS." : "Sound is disabled in macOS System Settings for SkinOS.")
                        .font(.system(size: 11)).foregroundStyle(Theme.muted)
                }
                if service.permission == .denied {
                    Text("Open \"Notifications → SkinOS\" in macOS System Settings and allow banners. Focus mode may also hide notifications.")
                        .font(.system(size: 11)).foregroundStyle(Theme.muted).fixedSize(horizontal: false, vertical: true)
                }
                preference("Friend messages", keyPath: \.messages)
                preference("Other Steam notifications", keyPath: \.steam)
                preference("Download completed or interrupted", keyPath: \.downloads)
                preference("Game launch errors", keyPath: \.gameErrors)
                Divider().overlay(Theme.divider)
                preference("Notification sound", keyPath: \.sound)
                preference("Show notification previews", keyPath: \.previews)
                Text("Messages in an open active chat are not shown as banners. Changes are saved immediately. Notifications arrive while SkinOS is running and connected to Steam.")
                    .font(.system(size: 11)).foregroundStyle(Theme.muted).fixedSize(horizontal: false, vertical: true)
                HStack {
                    Button("Send Test Notification") { service.sendTest() }
                        .disabled(!signedIn || service.requestingPermission || service.permission == .denied || service.permission == .unavailable)
                    Spacer()
                    if service.requestingPermission { ProgressView().controlSize(.small) }
                }
                if let message = service.statusMessage {
                    Text(message).font(.system(size: 11)).foregroundStyle(Theme.muted).fixedSize(horizontal: false, vertical: true)
                }
            }
        }.task { await service.refreshPermission() }
    }
    private func preference(_ title: String, keyPath: WritableKeyPath<NotificationPreferences, Bool>) -> some View {
        Toggle(title, isOn: Binding(get: { service.preferences[keyPath: keyPath] }, set: { service.setPreference(keyPath, $0) }))
            .font(.system(size: 12)).toggleStyle(.switch).controlSize(.small)
    }
}

struct NotificationsView: View {
    @ObservedObject var model: AppModel
    var body: some View {
        VStack(alignment: .leading, spacing: 24) {
            HStack {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Notifications").font(.system(size: 27, weight: .bold, design: .rounded)).tracking(-0.8)
                    Text("Steam messages and events from your games.").font(.system(size: 12)).foregroundStyle(Theme.muted)
                }
                Spacer()
                Button { model.section = .settings } label: { Label("Configure", systemImage: "slider.horizontal.3") }
                Button { model.refreshNotices() } label: { Image(systemName: "arrow.clockwise") }
                    .disabled(model.account == nil || model.noticesLoading || !model.coreReady).help("Refresh Steam notifications")
            }.buttonStyle(.bordered)
            if let error = model.noticesError {
                VStack(alignment: .leading, spacing: 9) {
                    Label("Failed to refresh Steam notifications", systemImage: "exclamationmark.triangle")
                        .font(.system(size: 12, weight: .medium)).foregroundStyle(.orange)
                    if !model.noticeItems.isEmpty {
                        Text("Showing saved notifications and local events. New Steam notifications may be missing.")
                            .font(.system(size: 11)).foregroundStyle(Theme.muted)
                    }
                    DisclosureGroup("Technical Details") {
                        Text(error).font(.system(size: 11)).foregroundStyle(Theme.muted)
                            .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading).padding(.top, 5)
                    }.font(.system(size: 11))
                    Button("Retry") { model.refreshNotices() }
                        .buttonStyle(.bordered).disabled(model.account == nil || model.noticesLoading || !model.coreReady)
                }.padding(13).background(Color.orange.opacity(0.07), in: RoundedRectangle(cornerRadius: 9))
            }
            if model.account == nil { WelcomeView(model: model) }
            else if model.noticesFeedState == .loading {
                ProgressView("Loading notifications…").frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if model.noticesFeedState == .failed {
                EmptyState(symbol: "bell.slash", title: "Notifications unavailable",
                           subtitle: "Could not check for new Steam events. Retry the request.")
            } else if model.noticesFeedState == .initial {
                EmptyState(symbol: "bell", title: "Notifications not loaded yet",
                           subtitle: "Click Refresh to fetch Steam events.")
            } else if model.noticesFeedState == .empty {
                EmptyState(symbol: "bell", title: "Nothing new yet", subtitle: "Steam notifications and download completion alerts will appear here.")
            } else {
                ScrollView {
                    LazyVStack(spacing: 10) {
                        if model.noticesFeedState == .refreshing {
                            ProgressView("Refreshing notifications. Showing last received data.")
                                .controlSize(.small).font(.system(size: 11))
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                        ForEach(model.noticeItems) { notice in
                            Button { model.openNotice(notice) } label: {
                                HStack(alignment: .top, spacing: 15) {
                                    Image(systemName: symbol(notice.kind)).font(.system(size: 18)).foregroundStyle(Theme.accent)
                                        .frame(width: 34, height: 34).background(Theme.accent.opacity(0.08), in: RoundedRectangle(cornerRadius: 9))
                                    VStack(alignment: .leading, spacing: 7) {
                                        Text(notice.title).font(.system(size: 13, weight: .semibold)).foregroundStyle(.white)
                                        Text(notice.body).font(.system(size: 12)).foregroundStyle(Theme.muted).multilineTextAlignment(.leading).lineLimit(4)
                                        Text(notice.timestamp, format: .dateTime.day().month().hour().minute()).font(.system(size: 9)).foregroundStyle(Theme.muted)
                                    }
                                    Spacer(minLength: 8)
                                    Image(systemName: "chevron.right").font(.system(size: 10)).foregroundStyle(Theme.muted).padding(.top, 10)
                                }.padding(17).frame(maxWidth: .infinity, alignment: .leading).background(Theme.surface, in: RoundedRectangle(cornerRadius: 12)).contentShape(Rectangle())
                            }.buttonStyle(.plain)
                        }
                    }.padding(.bottom, 10)
                }.scrollIndicators(.hidden)
            }
        }.padding(30).frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .onAppear { model.markVisibleNoticesRead(); if model.account != nil { model.refreshNotices() } }
    }
    private func symbol(_ kind: NotificationKind) -> String {
        switch kind { case .message: return "bubble.left.and.bubble.right"; case .download: return "arrow.down.circle"; case .game: return "gamecontroller"; case .steam, .test: return "bell" }
    }
}
