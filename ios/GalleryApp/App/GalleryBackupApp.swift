// UNVERIFIED (needs Xcode): SwiftUI app entry, UIApplicationDelegate hooks.
import GalleryCore
import SwiftUI
import UIKit

@main
struct GalleryBackupApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @ObservedObject private var controller = BackupController.shared
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(controller)
        }
        .onChange(of: scenePhase) { phase in
            switch phase {
            case .active: controller.sceneBecameActive()
            case .background: controller.sceneEnteredBackground()
            default: break
            }
        }
    }
}

final class AppDelegate: NSObject, UIApplicationDelegate {
    func application(_ application: UIApplication,
                     didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil) -> Bool {
        // BGTaskScheduler registration must happen before launch finishes.
        BackgroundTasks.register()
        _ = ConditionsMonitor.shared
        // Re-attach to the background session so completions of tasks that finished while
        // the app was not running are delivered.
        BackgroundUploadSession.shared.activate()
        return true
    }

    /// (b) The system relaunched the app for background-session events.
    func application(_ application: UIApplication, handleEventsForBackgroundURLSession identifier: String,
                     completionHandler: @escaping () -> Void) {
        guard identifier == AppConfig.backgroundSessionID else {
            completionHandler()
            return
        }
        BackgroundUploadSession.shared.setEventsCompletion(completionHandler)
        BackgroundUploadSession.shared.activate()
    }
}
