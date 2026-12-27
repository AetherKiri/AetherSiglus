import SwiftUI

@main
struct SiglusLauncherApp: App {
    @StateObject private var library = GameLibrary()

    init() {
        AchievementNotifications.install()
    }

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environmentObject(library)
        }
    }
}
