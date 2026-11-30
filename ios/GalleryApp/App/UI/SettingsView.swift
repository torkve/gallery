// UNVERIFIED (needs Xcode): settings and unpair.
import GalleryCore
import SwiftUI

struct SettingsView: View {
    @EnvironmentObject private var controller: BackupController
    @State private var confirmUnpair = false
    @State private var unpairWarning = false

    var body: some View {
        Form {
            Section {
                Toggle("settings.backupEnabled", isOn: binding(\.backupEnabled))
            }
            Section {
                Toggle("settings.cellular", isOn: binding(\.allowCellular))
                Toggle("settings.cellularVideos", isOn: binding(\.allowCellularForVideos))
                    .disabled(!controller.settings.allowCellular)
                Toggle("settings.icloud", isOn: binding(\.allowICloudDownload))
            } header: {
                Text("settings.network")
            } footer: {
                Text("settings.networkFooter")
            }
            Section("settings.power") {
                Toggle("settings.lowPower", isOn: binding(\.allowInLowPowerMode))
                Toggle("settings.charging", isOn: binding(\.requireCharging))
            }
            Section {
                Toggle("settings.uploadExtension", isOn: binding(\.useUploadExtension))
            } footer: {
                Text("settings.uploadExtensionFooter")
            }
            Section {
                Toggle("settings.deletions", isOn: binding(\.propagateDeletions))
            } footer: {
                Text("settings.deletionsFooter")
            }
            if let p = controller.pairing {
                Section("settings.device") {
                    LabeledContent("settings.server", value: p.origin.value)
                    LabeledContent("settings.deviceName", value: p.deviceName)
                    LabeledContent("settings.account", value: p.userDisplayName)
                    LabeledContent("settings.scopes", value: p.scopes.joined(separator: ", "))
                }
                Section {
                    Button("settings.unpair", role: .destructive) { confirmUnpair = true }
                } footer: {
                    Text("settings.unpairFooter")
                }
            }
        }
        .navigationTitle("settings.title")
        .confirmationDialog("settings.unpairConfirm", isPresented: $confirmUnpair, titleVisibility: .visible) {
            Button("settings.unpair", role: .destructive) {
                Task { unpairWarning = !(await controller.unpair()) }
            }
        }
        .alert("settings.unpairOffline", isPresented: $unpairWarning) {
            Button("common.ok", role: .cancel) {}
        }
    }

    private func binding(_ kp: WritableKeyPath<BackupSettings, Bool>) -> Binding<Bool> {
        Binding(get: { controller.settings[keyPath: kp] }, set: { v in
            var s = controller.settings
            s[keyPath: kp] = v
            controller.apply(s)
        })
    }
}
