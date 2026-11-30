// UNVERIFIED (needs Xcode and a device): pairing UI, QR scanning (VisionKit / AVFoundation).
import AVFoundation
import GalleryCore
import SwiftUI
import UIKit
import VisionKit

struct PairingView: View {
    @EnvironmentObject private var controller: BackupController
    @State private var pasted = ""
    @State private var scanning = false
    @State private var parsed: PairingPayload?
    @State private var deviceName = UIDevice.current.name
    @State private var error: String?
    @State private var busy = false

    var body: some View {
        Form {
            Section {
                Text("pairing.intro")
                    .font(.callout)
            }
            Section("pairing.scanSection") {
                Button {
                    scanning = true
                } label: {
                    Label("pairing.scan", systemImage: "qrcode.viewfinder")
                }
            }
            Section("pairing.pasteSection") {
                TextField("pairing.pastePlaceholder", text: $pasted, axis: .vertical)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .font(.system(.footnote, design: .monospaced))
                Button("pairing.usePasted") { accept(pasted) }
                    .disabled(pasted.isEmpty)
            }
            if let parsed {
                Section("pairing.confirmSection") {
                    // PROTOCOL.md §3.1: show the server to the user before connecting.
                    LabeledContent("pairing.server", value: parsed.server.value)
                    TextField("pairing.deviceName", text: $deviceName)
                    Button {
                        Task { await pair(parsed) }
                    } label: {
                        if busy { ProgressView() } else { Text("pairing.connect") }
                    }
                    .disabled(busy || deviceName.trimmingCharacters(in: .whitespaces).isEmpty)
                }
            }
            if let error {
                Section { Text(error).foregroundStyle(.red) }
            }
        }
        .navigationTitle("pairing.title")
        .sheet(isPresented: $scanning) {
            QRScannerView { text in
                scanning = false
                accept(text)
            }
            .ignoresSafeArea()
        }
    }

    private func accept(_ text: String) {
        do {
            parsed = try PairingPayload.parse(text)
            error = nil
        } catch {
            parsed = nil
            self.error = String(format: NSLocalizedString("pairing.invalid", comment: ""), String(describing: error))
        }
    }

    private func pair(_ p: PairingPayload) async {
        busy = true
        defer { busy = false }
        do {
            try await controller.pair(p, deviceName: deviceName.trimmingCharacters(in: .whitespaces))
        } catch let e as ApiError where e.code == ErrorCode.pairingCodeInvalid {
            error = NSLocalizedString("pairing.codeInvalid", comment: "")
            parsed = nil
        } catch let e as ApiError where e.isBackpressure {
            // 429, or 503 from the global request limits: wait at least Retry-After.
            error = String(format: NSLocalizedString("pairing.rateLimited", comment: ""), Int(e.retryAfterSeconds ?? 60))
        } catch {
            self.error = (error as? LocalizedError)?.errorDescription ?? String(describing: error)
        }
    }
}

/// QR scanner: VisionKit `DataScannerViewController` where supported (iOS 16, A12+),
/// otherwise an `AVCaptureMetadataOutput` QR reader.
struct QRScannerView: UIViewControllerRepresentable {
    let onCode: (String) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(onCode: onCode) }

    func makeUIViewController(context: Context) -> UIViewController {
        if DataScannerViewController.isSupported && DataScannerViewController.isAvailable {
            let vc = DataScannerViewController(recognizedDataTypes: [.barcode(symbologies: [.qr])],
                                               qualityLevel: .balanced, recognizesMultipleItems: false,
                                               isHighFrameRateTrackingEnabled: false, isHighlightingEnabled: true)
            vc.delegate = context.coordinator
            return ScannerHost(scanner: vc)
        }
        let vc = AVQRScannerController()
        vc.onCode = { context.coordinator.deliver($0) }
        return vc
    }

    func updateUIViewController(_ vc: UIViewController, context: Context) {}

    final class Coordinator: NSObject, DataScannerViewControllerDelegate {
        let onCode: (String) -> Void
        private var delivered = false
        init(onCode: @escaping (String) -> Void) { self.onCode = onCode }

        func deliver(_ s: String) {
            guard !delivered else { return }
            delivered = true
            onCode(s)
        }

        func dataScanner(_ dataScanner: DataScannerViewController, didAdd addedItems: [RecognizedItem],
                         allItems: [RecognizedItem]) {
            for item in addedItems {
                if case .barcode(let b) = item, let s = b.payloadStringValue, s.hasPrefix(PairingPayload.scheme) {
                    dataScanner.stopScanning()
                    deliver(s)
                    return
                }
            }
        }
    }
}

/// Hosts the VisionKit scanner and starts scanning once it is on screen
/// (`startScanning()` throws while the view is not visible).
final class ScannerHost: UIViewController {
    let scanner: DataScannerViewController
    init(scanner: DataScannerViewController) {
        self.scanner = scanner
        super.init(nibName: nil, bundle: nil)
    }
    required init?(coder: NSCoder) { nil }

    override func viewDidLoad() {
        super.viewDidLoad()
        addChild(scanner)
        scanner.view.frame = view.bounds
        scanner.view.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        view.addSubview(scanner.view)
        scanner.didMove(toParent: self)
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        try? scanner.startScanning()
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        scanner.stopScanning()
    }
}

final class AVQRScannerController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
    var onCode: ((String) -> Void)?
    private let session = AVCaptureSession()
    private var preview: AVCaptureVideoPreviewLayer?

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black
        AVCaptureDevice.requestAccess(for: .video) { [weak self] granted in
            DispatchQueue.main.async { if granted { self?.configure() } }
        }
    }

    private func configure() {
        guard let device = AVCaptureDevice.default(for: .video), let input = try? AVCaptureDeviceInput(device: device),
              session.canAddInput(input) else { return }
        session.addInput(input)
        let output = AVCaptureMetadataOutput()
        guard session.canAddOutput(output) else { return }
        session.addOutput(output)
        output.setMetadataObjectsDelegate(self, queue: .main)
        output.metadataObjectTypes = [.qr]
        let layer = AVCaptureVideoPreviewLayer(session: session)
        layer.videoGravity = .resizeAspectFill
        layer.frame = view.bounds
        view.layer.addSublayer(layer)
        preview = layer
        let s = session
        DispatchQueue.global(qos: .userInitiated).async { s.startRunning() }
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        preview?.frame = view.bounds
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        let s = session
        DispatchQueue.global().async { s.stopRunning() }
    }

    func metadataOutput(_ output: AVCaptureMetadataOutput, didOutput objects: [AVMetadataObject], from connection: AVCaptureConnection) {
        for o in objects {
            if let code = o as? AVMetadataMachineReadableCodeObject, let s = code.stringValue, s.hasPrefix(PairingPayload.scheme) {
                session.stopRunning()
                onCode?(s)
                return
            }
        }
    }
}
