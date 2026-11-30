// UNVERIFIED (needs Xcode): status, progress and history.
import GalleryCore
import SwiftUI

struct StatusView: View {
    @EnvironmentObject private var controller: BackupController

    var body: some View {
        List {
            Section {
                if controller.running {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("status.running").font(.headline)
                        if let item = controller.currentItem {
                            Text(item).font(.footnote).foregroundStyle(.secondary)
                        }
                        if let p = controller.currentProgress {
                            ProgressView(value: p)
                        } else {
                            ProgressView()
                        }
                    }
                } else if let why = controller.blockedReason {
                    Label(reasonText(why), systemImage: "pause.circle")
                } else {
                    Label("status.idle", systemImage: "checkmark.circle")
                }
                Button("status.backupNow") { controller.runNow() }
                    .disabled(controller.running)
            }
            if let s = controller.status {
                Section("status.counts") {
                    LabeledContent("status.pending", value: "\(s.pending)")
                    LabeledContent("status.done", value: "\(s.done)")
                    LabeledContent("status.failed", value: "\(s.failed)")
                    LabeledContent("status.excluded", value: "\(s.counts[.excluded] ?? 0)")
                    LabeledContent("status.ignored", value: "\(s.counts[.ignored] ?? 0)")
                }
                if let r = s.lastRun {
                    Section("status.lastRun") {
                        LabeledContent("status.lastRunAt", value: r.startedAt.formatted(date: .abbreviated, time: .shortened))
                        LabeledContent("status.uploaded", value: "\(r.uploaded)")
                        LabeledContent("status.linked", value: "\(r.linked)")
                        LabeledContent("status.bytes", value: ByteCountFormatter.string(fromByteCount: r.bytesSent, countStyle: .file))
                        if r.deletionsHeldBack { Text("status.deletionsHeldBack").font(.footnote) }
                        if let why = r.stopReason, why != "stopped" { Text(why).font(.footnote).foregroundStyle(.orange) }
                        if let n = r.deltasRefused, n > 0 {
                            // invalid / rekey_conflict: per-item errors are in the history.
                            Text(String(format: NSLocalizedString("status.deltasRefused", comment: ""), n))
                                .font(.footnote).foregroundStyle(.orange)
                        }
                    }
                }
                Section("status.history") {
                    NavigationLink("status.showHistory") { HistoryView(entries: s.recent) }
                }
            }
            if let e = controller.lastError {
                Section { Text(e).font(.footnote).foregroundStyle(.red) }
            }
            Section("status.access") {
                switch controller.photoAccess {
                case .full: Text("access.full")
                case .limited:
                    Text("access.limited")
                    Button("access.manageSelection") { controller.presentLimitedPicker() }
                case .notDetermined:
                    Button("access.request") { Task { await controller.requestPhotoAccess() } }
                case .denied, .restricted:
                    Text("access.denied")
                    if let url = URL(string: UIApplication.openSettingsURLString) {
                        Link("access.openSettings", destination: url)
                    }
                }
            }
            Section {
                // DESIGN.md §11.3: reliable but not instantaneous; say so.
                Text("status.backgroundNote").font(.footnote).foregroundStyle(.secondary)
                Text(controller.uploadExtensionActive ? "status.extensionOn" : "status.extensionOff")
                    .font(.footnote).foregroundStyle(.secondary)
            }
        }
        .navigationTitle("status.title")
        .refreshable { controller.runNow() }
        .onAppear { controller.refreshStatus(); controller.refreshBlockedReason() }
    }
}

struct HistoryView: View {
    let entries: [HistoryEntry]

    var body: some View {
        List(Array(entries.enumerated()), id: \.offset) { _, e in
            VStack(alignment: .leading, spacing: 2) {
                HStack {
                    Image(systemName: icon(e.kind)).foregroundStyle(color(e.kind))
                    Text(e.fileName ?? NSLocalizedString("history.library", comment: "")).font(.subheadline)
                    Spacer()
                    Text(e.at.formatted(date: .omitted, time: .shortened)).font(.caption).foregroundStyle(.secondary)
                }
                if let role = e.role, role != .original {
                    Text(LocalizedStringKey("role.\(role.rawValue)")).font(.caption).foregroundStyle(.secondary)
                }
                // Per-item errors are shown verbatim (server error code + HTTP status).
                Text(e.message).font(.caption).foregroundStyle(e.kind == .failed ? .red : .secondary)
            }
        }
        .navigationTitle("status.history")
    }

    private func icon(_ k: HistoryEntry.Kind) -> String {
        switch k {
        case .uploaded: return "arrow.up.circle.fill"
        case .linked: return "link.circle.fill"
        case .failed, .error: return "exclamationmark.triangle.fill"
        case .ignored: return "nosign"
        case .deltaSent: return "arrow.triangle.2.circlepath"
        case .info: return "info.circle"
        }
    }

    private func color(_ k: HistoryEntry.Kind) -> Color {
        switch k {
        case .failed, .error: return .red
        case .ignored: return .orange
        default: return .accentColor
        }
    }
}
