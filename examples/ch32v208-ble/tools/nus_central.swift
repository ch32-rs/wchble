import Foundation
import CoreBluetooth

// Minimal macOS NUS client for the ch32v208-ble GATT milestone.
// Discovers NUS, subscribes to TX, writes "hello" to RX, reads RX back and
// expects the same bytes as a notification. Output is JSONL.

let targetName = "ch32v208"
let nusServiceID = CBUUID(string: "6e400001-b5a3-f393-e0a9-e50e24dcca9e")
let rxID = CBUUID(string: "6e400002-b5a3-f393-e0a9-e50e24dcca9e")
let txID = CBUUID(string: "6e400003-b5a3-f393-e0a9-e50e24dcca9e")

let usage = """
Usage: nus_central [--length BYTES] [--cycles COUNT] [--timeout SECONDS] [--hold-ms MS]
Defaults: 5-byte payload, 1 cycle, 20-second total timeout, no hold.
Matches the exact advertised name "ch32v208", then subscribes to TX, writes
the payload to RX, reads RX back and waits for the notification. --hold-ms
keeps the link up that long after the round trip, for air captures. Output is
JSONL.
"""

struct CLIError: Error, CustomStringConvertible {
    let description: String
    init(_ message: String) { description = message }
}

struct Options {
    var length = 5
    var cycles = 1
    var timeout = 20.0
    var holdMs = 0

    init(_ arguments: [String]) throws {
        var index = 0
        var seen = Set<String>()
        while index < arguments.count {
            let flag = arguments[index]
            guard seen.insert(flag).inserted else { throw CLIError("duplicate option \(flag)") }
            guard index + 1 < arguments.count else { throw CLIError("missing value for \(flag)") }
            let value = arguments[index + 1]
            switch flag {
            case "--length":
                guard let count = Int(value), (1...64).contains(count) else {
                    throw CLIError("--length must be in 1...64")
                }
                length = count
            case "--cycles":
                guard let count = Int(value), (1...1000).contains(count) else {
                    throw CLIError("--cycles must be in 1...1000")
                }
                cycles = count
            case "--timeout":
                guard let seconds = Double(value), seconds.isFinite, seconds > 0, seconds <= 3600 else {
                    throw CLIError("--timeout must be finite and in (0, 3600]")
                }
                timeout = seconds
            case "--hold-ms":
                guard let ms = Int(value), (0...60000).contains(ms) else {
                    throw CLIError("--hold-ms must be in 0...60000")
                }
                holdMs = ms
            default: throw CLIError("unknown option \(flag)")
            }
            index += 2
        }
    }
}

func monotonic() -> Double { Double(DispatchTime.now().uptimeNanoseconds) / 1_000_000_000 }

func emit(_ event: String, _ fields: [String: Any] = [:]) {
    var row = fields
    row["event"] = event
    row["monotonic_seconds"] = monotonic()
    do {
        let data = try JSONSerialization.data(withJSONObject: row, options: [.sortedKeys])
        FileHandle.standardOutput.write(data)
        FileHandle.standardOutput.write(Data([10]))
    } catch {
        FileHandle.standardError.write(Data("JSON encoding failed: \(error)\n".utf8))
        exit(2)
    }
}

final class NusTest: NSObject, CBCentralManagerDelegate, CBPeripheralDelegate {
    let options: Options
    let started = monotonic()
    var manager: CBCentralManager!
    var watchdog: Timer?
    var signals: [DispatchSourceSignal] = []
    var target: CBPeripheral?
    var lockedID: UUID?
    var phase = "initializing"
    var cancelAt: Double?
    var connections = 0
    var reads = 0
    var writes = 0
    var notifications = 0
    var subscriptions = 0
    var nus: CBService?
    var rx: CBCharacteristic?
    var tx: CBCharacteristic?
    var writeAcknowledged = false
    var readBack = false
    var notificationReceived = false

    init(options: Options) { self.options = options; super.init() }

    /// Deterministic payload so the readback and notification can be compared.
    var payload: Data {
        Data((0..<options.length).map { UInt8(0x41 + $0 % 26) })
    }

    func start() {
        emit("start", ["name": targetName, "cycles": options.cycles,
                       "timeout_seconds": options.timeout, "length": options.length,
                       "hold_ms": options.holdMs,
                       "service": nusServiceID.uuidString.lowercased(),
                       "rx": rxID.uuidString.lowercased(),
                       "tx": txID.uuidString.lowercased()])
        for number in [SIGINT, SIGTERM] {
            signal(number, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: number, queue: .main)
            source.setEventHandler { [weak self] in self?.fail(code: 130, reason: "interrupted") }
            source.resume()
            signals.append(source)
        }
        watchdog = Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { [weak self] _ in
            self?.tick()
        }
        manager = CBCentralManager(delegate: self, queue: nil,
                                   options: [CBCentralManagerOptionShowPowerAlertKey: false])
    }

    func tick() {
        let now = monotonic()
        if phase == "cleanup" {
            if now - (cancelAt ?? now) >= 2 {
                exitNow(code: 5, reason: "disconnect_cleanup_timeout")
            }
            return
        }
        guard phase != "done" else { return }
        if now - started >= options.timeout {
            fail(code: phase == "initializing" ? 3 : 4, reason: "timeout_\(phase)")
        }
    }

    func scan() {
        phase = "scanning"
        target = nil
        lockedID = nil
        nus = nil
        rx = nil
        tx = nil
        writeAcknowledged = false
        readBack = false
        notificationReceived = false
        manager.scanForPeripherals(withServices: nil,
                                   options: [CBCentralManagerScanOptionAllowDuplicatesKey: true])
        emit("scan_started")
    }

    func fail(code: Int32 = 5, reason: String) {
        guard phase != "done", phase != "cleanup" else { return }
        emit("error", ["reason": reason, "phase": phase])
        manager?.stopScan()
        if let target = target, target.state != .disconnected {
            cancelAt = monotonic()
            phase = "cleanup"
            manager.cancelPeripheralConnection(target)
        } else {
            exitNow(code: code, reason: reason)
        }
    }

    func exitNow(code: Int32, reason: String) {
        phase = "done"
        watchdog?.invalidate()
        manager?.stopScan()
        emit("summary", ["exit_code": code, "reason": reason, "connections": connections,
                         "reads": reads, "writes": writes, "notifications": notifications,
                         "subscriptions": subscriptions, "elapsed_seconds": monotonic() - started])
        exit(code)
    }

    func centralManagerDidUpdateState(_ central: CBCentralManager) {
        emit("bluetooth_state", ["state": central.state.rawValue,
                                 "authorization": CBManager.authorization.rawValue])
        guard phase != "cleanup", phase != "done" else { return }
        switch central.state {
        case .poweredOn:
            if phase == "initializing" { scan() }
        case .unauthorized: fail(code: 3, reason: "bluetooth_unauthorized")
        case .poweredOff: fail(code: 3, reason: "bluetooth_powered_off")
        case .unsupported: fail(code: 3, reason: "bluetooth_unsupported")
        case .resetting: fail(code: 3, reason: "bluetooth_reset")
        default: break
        }
    }

    func centralManager(_ central: CBCentralManager, didDiscover peripheral: CBPeripheral,
                        advertisementData: [String: Any], rssi RSSI: NSNumber) {
        guard phase == "scanning",
              advertisementData[CBAdvertisementDataLocalNameKey] as? String == targetName else { return }
        lockedID = peripheral.identifier
        target = peripheral
        phase = "connecting"
        central.stopScan()
        emit("scan_match", ["id": peripheral.identifier.uuidString, "rssi": RSSI])
        central.connect(peripheral, options: nil)
    }

    func centralManager(_ central: CBCentralManager, didConnect peripheral: CBPeripheral) {
        guard phase == "connecting", peripheral.identifier == lockedID else {
            fail(reason: "unexpected_connect_callback")
            return
        }
        peripheral.delegate = self
        connections += 1
        phase = "services"
        emit("connected", ["id": peripheral.identifier.uuidString])
        peripheral.discoverServices([nusServiceID])
    }

    func centralManager(_ central: CBCentralManager, didFailToConnect peripheral: CBPeripheral,
                        error: Error?) {
        emit("connect_failed", ["error": error?.localizedDescription as Any? ?? NSNull()])
        if phase == "cleanup" { exitNow(code: 5, reason: "connect_failed") }
        else { fail(reason: "connect_failed") }
    }

    func centralManager(_ central: CBCentralManager, didDisconnectPeripheral peripheral: CBPeripheral,
                        error: Error?) {
        let expected = phase == "cancelling" && peripheral.identifier == lockedID
        emit("disconnected", ["expected": expected,
                              "error": error?.localizedDescription as Any? ?? NSNull()])
        if phase == "cleanup" { exitNow(code: 5, reason: "unexpected_disconnect") }
        guard expected, error == nil else { fail(reason: "unexpected_disconnect"); return }
        if connections < options.cycles {
            emit("cycle_done", ["cycle": connections, "cycles": options.cycles])
            scan()
        } else {
            exitNow(code: 0, reason: "nus_round_trip_ok")
        }
    }

    func peripheral(_ peripheral: CBPeripheral, didDiscoverServices error: Error?) {
        guard phase == "services", peripheral.identifier == lockedID, error == nil else {
            fail(reason: "service_discovery_failed")
            return
        }
        let matches = peripheral.services?.filter { $0.uuid == nusServiceID } ?? []
        guard matches.count == 1 else { fail(reason: "nus_service_missing"); return }
        nus = matches[0]
        emit("services_discovered", ["nus": nusServiceID.uuidString.lowercased()])
        phase = "characteristics"
        peripheral.discoverCharacteristics([rxID, txID], for: matches[0])
    }

    func peripheral(_ peripheral: CBPeripheral, didDiscoverCharacteristicsFor service: CBService,
                    error: Error?) {
        guard phase == "characteristics", peripheral.identifier == lockedID,
              service.uuid == nusServiceID, error == nil else {
            fail(reason: "characteristic_discovery_failed")
            return
        }
        for characteristic in service.characteristics ?? [] {
            if characteristic.uuid == rxID { rx = characteristic }
            if characteristic.uuid == txID { tx = characteristic }
        }
        guard let rx = rx, let tx = tx,
              rx.properties.contains(.read),
              rx.properties.contains(.write),
              tx.properties.contains(.notify) else {
            fail(reason: "nus_properties_invalid")
            return
        }
        emit("characteristics_discovered", ["rx_read": true, "rx_write": true, "tx_notify": true])
        subscribe(peripheral, tx: tx)
    }

    func subscribe(_ peripheral: CBPeripheral, tx: CBCharacteristic) {
        phase = "subscribing"
        emit("notify_requested", ["enabled": true])
        peripheral.setNotifyValue(true, for: tx)
    }

    func peripheral(_ peripheral: CBPeripheral, didUpdateNotificationStateFor changed: CBCharacteristic,
                    error: Error?) {
        guard phase == "subscribing", peripheral.identifier == lockedID,
              changed.uuid == txID, error == nil, changed.isNotifying else {
            fail(reason: "notify_state_failed")
            return
        }
        subscriptions += 1
        emit("notify_state", ["enabled": true])
        guard let rx = rx else { fail(reason: "rx_missing"); return }
        writeAcknowledged = false
        phase = "writing"
        emit("write_requested", ["hex": payload.map { String(format: "%02x", $0) }.joined()])
        peripheral.writeValue(payload, for: rx, type: .withResponse)
    }

    func peripheral(_ peripheral: CBPeripheral, didWriteValueFor changed: CBCharacteristic,
                    error: Error?) {
        guard phase == "writing", peripheral.identifier == lockedID,
              changed.uuid == rxID, error == nil, !writeAcknowledged else {
            fail(reason: "write_failed")
            return
        }
        writeAcknowledged = true
        writes += 1
        phase = "reading"
        emit("write_ack")
        emit("read_requested", ["characteristic": "6e400002"])
        peripheral.readValue(for: changed)
    }

    func peripheral(_ peripheral: CBPeripheral, didUpdateValueFor changed: CBCharacteristic,
                    error: Error?) {
        // A settled round trip ignores late or retransmitted values.
        guard phase != "cleanup", phase != "done", phase != "holding", phase != "cancelling" else {
            return
        }
        guard peripheral.identifier == lockedID, error == nil, let data = changed.value else {
            fail(reason: "value_update_failed")
            return
        }
        if changed.uuid == rxID && (phase == "reading" || phase == "waiting_notify") {
            guard !readBack, data == payload else { fail(reason: "readback_wrong_value"); return }
            readBack = true
            reads += 1
            emit("read_result", ["hex": data.map { String(format: "%02x", $0) }.joined()])
            if notificationReceived { finish(peripheral) } else { phase = "waiting_notify" }
        } else if changed.uuid == txID && phase != "writing" {
            guard !notificationReceived, data == payload else {
                fail(reason: "notification_wrong_value")
                return
            }
            notificationReceived = true
            notifications += 1
            emit("notification", ["hex": data.map { String(format: "%02x", $0) }.joined()])
            if readBack { finish(peripheral) }
        } else {
            fail(reason: "unexpected_value")
        }
    }

    func finish(_ peripheral: CBPeripheral) {
        guard phase != "holding", phase != "cancelling" else { return }
        if options.holdMs > 0 {
            phase = "holding"
            emit("hold_started", ["hold_ms": options.holdMs])
            DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(options.holdMs)) { [weak self] in
                // A timeout may have moved the run to cleanup; do not revive it.
                guard let self, self.phase == "holding", self.lockedID == peripheral.identifier else { return }
                self.cancel(peripheral)
            }
            return
        }
        cancel(peripheral)
    }

    func cancel(_ peripheral: CBPeripheral) {
        phase = "cancelling"
        emit("cancel_requested")
        manager.cancelPeripheralConnection(peripheral)
    }
}

do {
    let options = try Options(Array(CommandLine.arguments.dropFirst()))
    let test = NusTest(options: options)
    test.start()
    RunLoop.main.run()
} catch {
    FileHandle.standardError.write(Data("\(usage)\nerror: \(error)\n".utf8))
    exit(2)
}
