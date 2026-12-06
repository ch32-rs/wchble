import Foundation
import CoreBluetooth

// Minimal macOS NUS client for the ch32v208-ble GATT milestone.
// Discovers GAP + NUS, reads the device name, subscribes to TX, writes
// "hello" to RX and expects the same bytes back as a notification.

let targetName = "ch32v208"
let nusServiceID = CBUUID(string: "6e400001-b5a3-f393-e0a9-e50e24dcca9e")
let rxID = CBUUID(string: "6e400002-b5a3-f393-e0a9-e50e24dcca9e")
let txID = CBUUID(string: "6e400003-b5a3-f393-e0a9-e50e24dcca9e")
let gapServiceID = CBUUID(string: "1800")
let nameID = CBUUID(string: "2a00")
let payload = Data("hello".utf8)

let usage = """
Usage: nus_central [--cycles COUNT] [--timeout SECONDS]
Defaults: 1 cycle, 20-second total timeout.
Matches the exact advertised name "ch32v208", then runs one NUS round trip.
Output is JSONL.
"""

struct CLIError: Error, CustomStringConvertible {
    let description: String
    init(_ message: String) { description = message }
}

struct Options {
    var cycles = 1
    var timeout = 20.0

    init(_ arguments: [String]) throws {
        var index = 0
        var seen = Set<String>()
        while index < arguments.count {
            let flag = arguments[index]
            guard seen.insert(flag).inserted else { throw CLIError("duplicate option \(flag)") }
            guard index + 1 < arguments.count else { throw CLIError("missing value for \(flag)") }
            let value = arguments[index + 1]
            switch flag {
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
    var gap: CBService?
    var rx: CBCharacteristic?
    var tx: CBCharacteristic?
    var name: CBCharacteristic?
    var nusDiscoveryDone = false
    var gapDiscoveryDone = false
    var writeAcknowledged = false
    var notificationReceived = false
    var reportedName = ""

    init(options: Options) { self.options = options; super.init() }

    func start() {
        emit("start", ["name": targetName, "cycles": options.cycles,
                       "timeout_seconds": options.timeout,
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
        gap = nil
        rx = nil
        tx = nil
        name = nil
        nusDiscoveryDone = false
        gapDiscoveryDone = false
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
                         "subscriptions": subscriptions, "device_name": reportedName,
                         "elapsed_seconds": monotonic() - started])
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
        peripheral.discoverServices([nusServiceID, gapServiceID])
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
        exitNow(code: 0, reason: "nus_round_trip_ok")
    }

    func peripheral(_ peripheral: CBPeripheral, didDiscoverServices error: Error?) {
        guard phase == "services", peripheral.identifier == lockedID, error == nil else {
            fail(reason: "service_discovery_failed")
            return
        }
        for service in peripheral.services ?? [] {
            if service.uuid == nusServiceID { nus = service }
            if service.uuid == gapServiceID { gap = service }
        }
        guard let nus = nus else { fail(reason: "nus_service_missing"); return }
        emit("services_discovered", ["nus": nus.uuid.uuidString.lowercased(),
                                     "gap": gap?.uuid.uuidString.lowercased() as Any? ?? NSNull()])
        phase = "characteristics_nus"
        peripheral.discoverCharacteristics([rxID, txID], for: nus)
        if let gap = gap {
            peripheral.discoverCharacteristics([nameID], for: gap)
        } else {
            gapDiscoveryDone = true
        }
    }

    func peripheral(_ peripheral: CBPeripheral, didDiscoverCharacteristicsFor service: CBService,
                    error: Error?) {
        guard peripheral.identifier == lockedID, error == nil else {
            fail(reason: "characteristic_discovery_failed")
            return
        }
        if service.uuid == nusServiceID {
            guard phase == "characteristics_nus" else { return }
            for characteristic in service.characteristics ?? [] {
                if characteristic.uuid == rxID { rx = characteristic }
                if characteristic.uuid == txID { tx = characteristic }
            }
            nusDiscoveryDone = true
            emit("nus_characteristics", [
                "rx": rx != nil, "tx": tx != nil,
                "rx_write": rx?.properties.contains(.write) as Any? ?? false,
                "tx_notify": tx?.properties.contains(.notify) as Any? ?? false,
            ])
        } else if service.uuid == gapServiceID {
            for characteristic in service.characteristics ?? [] {
                if characteristic.uuid == nameID { name = characteristic }
            }
            gapDiscoveryDone = true
            emit("gap_characteristics", ["name": name != nil])
        }
        if nusDiscoveryDone && gapDiscoveryDone {
            guard let rx = rx, let tx = tx,
                  rx.properties.contains(.write), tx.properties.contains(.notify) else {
                fail(reason: "nus_properties_invalid")
                return
            }
            phase = "read_name"
            if let name = name {
                emit("read_requested", ["characteristic": "2a00"])
                peripheral.readValue(for: name)
            } else {
                subscribe(peripheral, tx: tx)
            }
        }
    }

    func peripheral(_ peripheral: CBPeripheral, didUpdateValueFor changed: CBCharacteristic,
                    error: Error?) {
        guard phase != "cleanup", phase != "done", peripheral.identifier == lockedID,
              error == nil else {
            fail(reason: "value_update_failed")
            return
        }
        if changed.uuid == nameID && phase == "read_name" {
            reads += 1
            reportedName = changed.value.flatMap { String(data: $0, encoding: .utf8) } ?? ""
            emit("read_result", ["characteristic": "2a00", "value": reportedName])
            guard let tx = tx else { fail(reason: "tx_missing"); return }
            subscribe(peripheral, tx: tx)
        } else if changed.uuid == txID && phase == "waiting_notify" {
            guard !notificationReceived, let data = changed.value, data == payload else {
                fail(reason: "notification_wrong_value")
                return
            }
            notificationReceived = true
            notifications += 1
            emit("notification", ["hex": data.map { String(format: "%02x", $0) }.joined()])
            phase = "cancelling"
            emit("cancel_requested")
            manager.cancelPeripheralConnection(peripheral)
        }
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
        phase = "waiting_notify"
        emit("write_ack")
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
