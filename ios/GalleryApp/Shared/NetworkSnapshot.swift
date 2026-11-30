// UNVERIFIED (needs Xcode and a device): Network framework.
import Foundation
import GalleryCore
import Network

/// One-shot network state for the upload extension (which has no long-lived monitor):
/// starts an `NWPathMonitor`, waits for the first path (≤ 2 s) and stops it. Charging state
/// is not available there, so it is reported as not charging (a "only while charging"
/// setting then keeps the extension idle — the app's BGProcessingTask covers that case).
enum NetworkSnapshot {
    static func conditions(timeout: TimeInterval = 2) async -> DeviceConditions {
        let monitor = NWPathMonitor()
        let queue = DispatchQueue(label: "gallery.netsnapshot")
        let path: NWPath? = await withCheckedContinuation { cont in
            let once = OnceFlag()
            monitor.pathUpdateHandler = { p in if once.fire() { cont.resume(returning: p) } }
            monitor.start(queue: queue)
            queue.asyncAfter(deadline: .now() + timeout) { if once.fire() { cont.resume(returning: nil) } }
        }
        monitor.cancel()
        let network: DeviceConditions.Network
        if let p = path, p.status == .satisfied {
            network = (p.usesInterfaceType(.wifi) || p.usesInterfaceType(.wiredEthernet)) ? .wifiOrWired : .cellular
        } else {
            network = .none
        }
        return DeviceConditions(network: network, lowDataMode: path?.isConstrained ?? false,
                                lowPowerMode: ProcessInfo.processInfo.isLowPowerModeEnabled, charging: false)
    }

    private final class OnceFlag: @unchecked Sendable {
        private let lock = NSLock()
        private var fired = false
        func fire() -> Bool {
            lock.lock(); defer { lock.unlock() }
            if fired { return false }
            fired = true
            return true
        }
    }
}
