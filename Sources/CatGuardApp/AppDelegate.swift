import AppKit
import SwiftUI

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate {
    private static let didShowFirstLaunchSettingsKey = "didShowFirstLaunchSettings"

    let coordinator = GuardCoordinator()

    private var updater: UpdateController?
    private var statusItemController: StatusItemController?
    private var settingsWindowController: NSWindowController?
    private var aboutWindowController: NSWindowController?
    private var reportWindowController: NSWindowController?
    private var reportModel: IssueReportModel?
    private var isFinishingTermination = false

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.accessory)
        let updater = UpdateController(gate: coordinator.updateGate)
        self.updater = updater
        updater.onError = { [weak self] message in self?.coordinator.reportUpdateIssue(message) }
        coordinator.onUpdateSafetyChanged = { [weak updater] in updater?.protectionChanged() }
        statusItemController = StatusItemController(
            coordinator: coordinator,
            showSettings: { [weak self] in self?.showSettings() },
            showAbout: { [weak self] in self?.showAbout() },
            showReportIssue: { [weak self] in self?.showReportIssue() },
            checkForUpdates: { [weak updater] in updater?.checkForUpdates() }
        )

        let isFirstLaunch = !UserDefaults.standard.bool(forKey: Self.didShowFirstLaunchSettingsKey)
        if isFirstLaunch || coordinator.rescuePhraseIssue != nil {
            UserDefaults.standard.set(true, forKey: Self.didShowFirstLaunchSettingsKey)
            showSettings()
        }

        coordinator.start(requestNotificationAuthorization: isFirstLaunch)
        updater.start()
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard !isFinishingTermination else { return .terminateNow }
        isFinishingTermination = true
        reportModel?.cancel()
        Task {
            await coordinator.stop()
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    private func showSettings() {
        if settingsWindowController == nil {
            settingsWindowController = makeWindowController(
                title: "CatGuard Settings",
                width: 560,
                height: 520,
                rootView: SettingsView(
                    coordinator: coordinator,
                    showReportIssue: { [weak self] in self?.showReportIssue() }
                )
            )
        }
        show(settingsWindowController)
    }

    private func showAbout() {
        if aboutWindowController == nil {
            aboutWindowController = makeWindowController(
                title: "About CatGuard",
                width: 480,
                height: 430,
                rootView: AboutView(showReportIssue: { [weak self] in self?.showReportIssue() })
            )
        }
        show(aboutWindowController)
    }

    private func showReportIssue() {
        if reportWindowController == nil {
            let os = ProcessInfo.processInfo.operatingSystemVersion
            let context = IssueReportContext(
                appVersion: Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "",
                os: "macOS \(os.majorVersion).\(os.minorVersion).\(os.patchVersion)"
            )
            let model = IssueReportModel(context: context, client: .live())
            let controller = makeWindowController(
                title: "Report Issue",
                width: 600,
                height: 640,
                rootView: ReportIssueView(model: model) { [weak self] in
                    self?.coordinator.issueDiagnostics(context: context).preview()
                }
            )
            controller.window?.delegate = self
            reportModel = model
            reportWindowController = controller
        }
        show(reportWindowController)
    }

    func windowWillClose(_ notification: Notification) {
        if let window = notification.object as? NSWindow, window === reportWindowController?.window {
            reportModel?.cancel()
        }
    }

    private func makeWindowController<Content: View>(
        title: String,
        width: CGFloat,
        height: CGFloat,
        rootView: Content
    ) -> NSWindowController {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: width, height: height),
            styleMask: [.titled, .closable, .miniaturizable],
            backing: .buffered,
            defer: false
        )
        window.title = title
        window.contentViewController = NSHostingController(rootView: rootView)
        window.center()
        window.isReleasedWhenClosed = false
        return NSWindowController(window: window)
    }

    private func show(_ controller: NSWindowController?) {
        NSApp.activate(ignoringOtherApps: true)
        controller?.showWindow(nil)
        controller?.window?.makeKeyAndOrderFront(nil)
    }
}
