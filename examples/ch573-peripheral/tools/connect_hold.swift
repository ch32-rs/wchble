import CoreBluetooth
import Foundation

// Connect to the CH573 peripheral, hold, disconnect, repeat. No GATT.
// Usage: connect_hold [cycles] [hold-seconds] [name] [connect-timeout-seconds]
// A non-zero connect timeout aborts a pending connect and retries at that
// cadence, which is how a peripheral that never answers the first connection
// event is exercised many times per minute.
let args = CommandLine.arguments
let cycles = Int(args.count > 1 ? args[1] : "3")!
let hold = Double(args.count > 2 ? args[2] : "10")!
let targetName = args.count > 3 ? args[3] : "wch573-p4"
let connectTimeout = Double(args.count > 4 ? args[4] : "0")!

final class Runner: NSObject, CBCentralManagerDelegate, CBPeripheralDelegate {
    var central: CBCentralManager!
    var peripheral: CBPeripheral?
    var lastPeripheral: CBPeripheral?
    var done = 0
    var connected = 0
    var attempts = 0
    var holding = false
    var generation = 0
    var connectTimer: DispatchWorkItem?

    override init() {
        super.init()
        central = CBCentralManager(delegate: self, queue: nil)
    }

    func centralManagerDidUpdateState(_ c: CBCentralManager) {
        print("state=\(c.state.rawValue)")
        if c.state == .poweredOn {
            c.scanForPeripherals(withServices: nil,
                                 options: [CBCentralManagerScanOptionAllowDuplicatesKey: false])
        }
    }

    func centralManager(_ c: CBCentralManager, didDiscover p: CBPeripheral,
                        advertisementData d: [String: Any], rssi r: NSNumber) {
        guard !holding, peripheral == nil else { return }
        guard let name = d[CBAdvertisementDataLocalNameKey] as? String,
              name == targetName else { return }
        print("found name=\(name) rssi=\(r)")
        lastPeripheral = p
        c.stopScan()
        begin(c, p)
    }

    // Start a connection attempt; with a connect timeout, cancel it and retry.
    func begin(_ c: CBCentralManager, _ p: CBPeripheral) {
        generation += 1
        let g = generation
        connectTimer?.cancel()
        peripheral = p
        holding = true
        attempts += 1
        c.connect(p, options: nil)
        guard connectTimeout > 0 else { return }
        let work = DispatchWorkItem {
            guard g == self.generation else { return }
            c.cancelPeripheralConnection(p)
            self.peripheral = nil
            self.holding = false
            self.generation += 1
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) {
                self.begin(c, p)
            }
        }
        connectTimer = work
        DispatchQueue.main.asyncAfter(deadline: .now() + connectTimeout, execute: work)
    }

    func centralManager(_ c: CBCentralManager, didConnect p: CBPeripheral) {
        connected += 1
        generation += 1
        connectTimer?.cancel()
        print("connected cycle=\(connected) attempt=\(attempts)")
        p.delegate = self
        holding = true
        DispatchQueue.main.asyncAfter(deadline: .now() + hold) {
            print("disconnect cycle=\(self.connected)")
            c.cancelPeripheralConnection(p)
        }
    }

    func centralManager(_ c: CBCentralManager, didFailToConnect p: CBPeripheral, error: Error?) {
        print("failed error=\(error.map(String.init(describing:)) ?? "none")")
        generation += 1
        connectTimer?.cancel()
        peripheral = nil
        holding = false
        if let p = lastPeripheral {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) {
                self.begin(c, p)
            }
        } else {
            c.scanForPeripherals(withServices: nil, options: nil)
        }
    }

    func centralManager(_ c: CBCentralManager, didDisconnectPeripheral p: CBPeripheral, error: Error?) {
        print("disconnected error=\(error.map(String.init(describing:)) ?? "none")")
        done += 1
        generation += 1
        connectTimer?.cancel()
        peripheral = nil
        holding = false
        if done >= cycles {
            print("cycles=\(done) ok")
            exit(0)
        }
        if let p = lastPeripheral {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) {
                self.begin(c, p)
            }
        } else {
            c.scanForPeripherals(withServices: nil, options: nil)
        }
    }
}

let runner = Runner()
DispatchQueue.main.asyncAfter(deadline: .now() + 120) {
    print("timeout cycles=\(runner.done) connected=\(runner.connected) attempts=\(runner.attempts)")
    exit(runner.done >= cycles ? 0 : 2)
}
RunLoop.main.run()
