import Testing
@testable import SkinOS

struct DownloadFailurePresentationTests {
    @Test func accessDeniedSuggestsInspectingAccountWithoutInventingOwnership() {
        let raw = "Account cannot download depot 373307 (Steam result 15)"
        let failure = DownloadFailurePresentation(raw)
        #expect(failure.cause == .accessDenied)
        #expect(failure.action == .inspectAccount)
        #expect(failure.diagnostic == raw)
        for unrecognized in [
            "Account cannot download depot 373307 (Steam result 2)",
            "Account cannot download depot 373307 (Steam result 150)",
            "Other error: \(raw)",
            "\(raw)\nThe cause is different"
        ] {
            let fallback = DownloadFailurePresentation(unrecognized)
            #expect(fallback.cause == .unknown)
            #expect(fallback.action == .inspectDetails)
            #expect(fallback.diagnostic == unrecognized)
        }
    }

    @Test func knownTransportFailuresOfferRetryAndPreserveOriginalDiagnostic() {
        for raw in ["Steam request timed out", "Failed to fetch game files: request timed out"] {
            let failure = DownloadFailurePresentation(raw)
            #expect(failure.cause == .timeout)
            #expect(failure.action == .retry)
            #expect(failure.diagnostic == raw)
        }
        for raw in ["Steam returned no usable HTTPS content servers",
                    "Failed to fetch game files: connection failed",
                    "Failed to fetch game files: content transfer interrupted"] {
            let failure = DownloadFailurePresentation(raw)
            #expect(failure.cause == .connection)
            #expect(failure.action == .retry)
            #expect(failure.diagnostic == raw)
        }
    }

    @Test func diskSpaceAndCoreFailureHaveDifferentRecoveryActions() {
        let space = DownloadFailurePresentation("Insufficient space: need 512 MB more, 12 MB available")
        #expect(space.cause == .diskSpace)
        #expect(space.action == .freeSpace)
        let disconnected = DownloadFailurePresentation("No connection to SkinOS Core. Restart the app.")
        #expect(disconnected.cause == .coreUnavailable)
        #expect(disconnected.action == .restartClient)
    }

    @Test func unknownOrMissingReasonsDoNotInventDiagnosis() {
        for raw in ["Steam result 15", "License was not checked", "HTTP 403", "Unexpected private fixture error"] {
            let failure = DownloadFailurePresentation(raw)
            #expect(failure.cause == .unknown)
            #expect(failure.action == .inspectDetails)
            #expect(failure.diagnostic == raw)
        }
        #expect(DownloadFailurePresentation(nil).diagnostic == nil)
        #expect(DownloadFailurePresentation("").diagnostic == nil)
        #expect(DownloadFailurePresentation(nil).cause == .unknown)
    }
}
