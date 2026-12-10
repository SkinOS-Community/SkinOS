import Foundation

struct DownloadFailurePresentation: Equatable {
    enum Cause: Equatable { case accessDenied, timeout, connection, diskSpace, coreUnavailable, unknown }
    enum Action: Equatable { case inspectAccount, retry, freeSpace, restartClient, inspectDetails }

    let cause: Cause
    let action: Action
    let title: String
    let guidance: String
    let diagnostic: String?

    init(_ message: String?) {
        diagnostic = message.flatMap { $0.isEmpty ? nil : $0 }
        let raw = message?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        // Match the downloader's complete messages, not arbitrary substrings in an error chain.
        if raw.range(of: #"^Account cannot download depot [0-9]+ \(Steam result 15\)$"#,
                     options: .regularExpression) != nil {
            cause = .accessDenied
            action = .inspectAccount
            title = "Steam denied access to the game files."
            guidance = "Check which account is selected in SkinOS and whether it has access to the selected content. This response does not specify the exact reason."
        } else if ["Steam request timed out", "Failed to fetch game files: request timed out"].contains(raw) {
            cause = .timeout
            action = .retry
            title = "Steam server did not respond in time."
            guidance = "Check your internet connection and retry the download."
        } else if ["Failed to fetch game files: connection failed",
                   "Failed to fetch game files: content transfer interrupted",
                   "Failed to fetch game files: content server unavailable",
                   "Steam returned no usable HTTPS content servers"].contains(raw) {
            cause = .connection
            action = .retry
            title = "Could not fetch files from the download server."
            guidance = "Check your internet connection and retry the download. You can change the download region in Settings."
        } else if raw.range(of: #"^Insufficient space: need [0-9]+ MB more, [0-9]+ MB available$"#,
                            options: .regularExpression) != nil {
            cause = .diskSpace
            action = .freeSpace
            title = "Not enough disk space to install."
            guidance = "Free up space on the selected library drive and retry the download. The required amount is shown in Details."
        } else if raw == "No connection to SkinOS Core. Restart the app."
                    || raw == "Connection lost. Retry the download after restarting." {
            cause = .coreUnavailable
            action = .restartClient
            title = "Connection to the downloader was lost."
            guidance = "Restart SkinOS, then refresh the queue to check download status."
        } else {
            cause = .unknown
            action = .inspectDetails
            title = "Download operation failed."
            guidance = diagnostic == nil
                ? "The downloader did not provide details. Refresh the queue to check download status."
                : "Unrecognized failure reason. Open technical details to inspect or copy them for a bug report."
        }
    }
}
