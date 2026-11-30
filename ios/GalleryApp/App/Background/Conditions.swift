// UNVERIFIED (needs Xcode and a device): Network framework, battery and power state.
import Foundation
import GalleryCore
import Network
import UIKit

/// Current network / power / battery state as `DeviceConditions` (Wi-Fi only vs cellular,
/// Low Data Mode, Low Power Mode, charging).
final class ConditionsMonitor: @unchecked Sendable {
    static let shared = ConditionsMonitor()

    private let monitor = NWPathMonitor()
    private let queue = DispatchQueue(label: "gallery.conditions")
    private let lock = NSLock()
    private var path: NWPath?
    private var charging = false
    var onChange: (@Sendable () -> Void)?

    private init() {
        monitor.pathUpdateHandler = { [weak self] p in
            guard let self else { return }
            self.lock.lock(); self.path = p; self.lock.unlock()
            self.onChange?()
        }
        monitor.start(queue: queue)
        DispatchQueue.main.async { [weak self] in
            UIDevice.current.isBatteryMonitoringEnabled = true
            self?.updateBattery()
            NotificationCenter.default.addObserver(forName: UIDevice.batteryStateDidChangeNotification, object: nil,
                                                   queue: .main) { _ in self?.updateBattery() }
        }
    }

    /// Main thread only (UIDevice).
    private func updateBattery() {
        let s = UIDevice.current.batteryState
        lock.lock(); charging = s == .charging || s == .full; lock.unlock()
        onChange?()
    }

    /// Waits (briefly) for the first path update after launch.
    func ready(timeout: TimeInterval = 2) async {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            lock.lock(); let known = path != nil; lock.unlock()
            if known { return }
            try? await Task.sleep(nanoseconds: 50_000_000)
        }
    }

    var current: DeviceConditions {
        lock.lock()
        let p = path
        let isCharging = charging
        lock.unlock()
        let network: DeviceConditions.Network
        if let p, p.status == .satisfied {
            if p.usesInterfaceType(.wifi) || p.usesInterfaceType(.wiredEthernet) {
                network = .wifiOrWired
            } else if p.usesInterfaceType(.cellular) || p.isExpensive {
                network = .cellular
            } else {
                network = .wifiOrWired
            }
        } else {
            network = .none
        }
        return DeviceConditions(network: network, lowDataMode: p?.isConstrained ?? false,
                                lowPowerMode: ProcessInfo.processInfo.isLowPowerModeEnabled,
                                charging: isCharging)
    }
}
