import Foundation
import CoreWLAN
import CoreLocation

// When launched via `open -W`, stdout isn't captured — write to a file instead.
//
// Usage: aw-wifi-helper <output-path> [--location] [--accuracy <level>] [--no-reverse-geocode]
//
//   <output-path>          file to write the JSON result into (argv[1])
//   --location             also request a one-shot CoreLocation fix
//   --accuracy <level>     best | ten_meters | hundred_meters | kilometer | three_kilometers
//   --no-reverse-geocode   skip the CLGeocoder lookup (avoids a network round-trip to Apple)

struct Options {
    var outputPath: String?
    var wantsLocation = false
    var desiredAccuracy: CLLocationAccuracy = kCLLocationAccuracyHundredMeters
    var reverseGeocode = true
}

func accuracy(named name: String) -> CLLocationAccuracy {
    switch name.lowercased().replacingOccurrences(of: "-", with: "_") {
    case "best": return kCLLocationAccuracyBest
    case "ten_meters": return kCLLocationAccuracyNearestTenMeters
    case "hundred_meters": return kCLLocationAccuracyHundredMeters
    case "kilometer": return kCLLocationAccuracyKilometer
    case "three_kilometers": return kCLLocationAccuracyThreeKilometers
    default: return kCLLocationAccuracyHundredMeters
    }
}

func parseOptions() -> Options {
    var opts = Options()
    var positional: [String] = []
    let args = Array(CommandLine.arguments.dropFirst())

    var i = 0
    while i < args.count {
        switch args[i] {
        case "--location":
            opts.wantsLocation = true
        case "--no-reverse-geocode":
            opts.reverseGeocode = false
        case "--accuracy":
            i += 1
            if i < args.count { opts.desiredAccuracy = accuracy(named: args[i]) }
        default:
            positional.append(args[i])
        }
        i += 1
    }

    opts.outputPath = positional.first
    return opts
}

/// Writes the JSON result exactly once. The scan path, the location callbacks and
/// the timeout guard all race to finish first — whoever gets there wins.
final class ResultWriter {
    private let path: String?
    private let lock = NSLock()
    private var written = false

    init(path: String?) {
        self.path = path
    }

    /// Returns true if this call was the one that wrote the result.
    @discardableResult
    func write(_ obj: [String: Any]) -> Bool {
        lock.lock()
        if written {
            lock.unlock()
            return false
        }
        written = true
        lock.unlock()

        guard
            let data = try? JSONSerialization.data(withJSONObject: obj, options: [.sortedKeys]),
            let s = String(data: data, encoding: .utf8)
        else { return true }

        if let path = path {
            try? s.write(toFile: path, atomically: true, encoding: .utf8)
        } else {
            print(s)
        }
        return true
    }
}

final class Helper: NSObject, CLLocationManagerDelegate {
    private let opts: Options
    private let writer: ResultWriter
    private let lm = CLLocationManager()
    private let wifiClient = CWWiFiClient.shared()

    private var connectedSSID: String?
    private var networks: [String] = []

    init(options: Options) {
        self.opts = options
        self.writer = ResultWriter(path: options.outputPath)
        super.init()
        lm.delegate = self
        lm.desiredAccuracy = options.desiredAccuracy
    }

    // Location Services authorization gates both halves of this helper: CoreWLAN
    // refuses to report SSIDs without it (macOS 14+), and CoreLocation obviously
    // needs it for a position fix.
    func start() {
        switch lm.authorizationStatus {
        case .authorizedWhenInUse, .authorizedAlways:
            proceed()
        case .notDetermined:
            lm.requestWhenInUseAuthorization()
        case .denied, .restricted:
            finish(location: nil)
        @unknown default:
            finish(location: nil)
        }
    }

    func locationManagerDidChangeAuthorization(_ manager: CLLocationManager) {
        switch manager.authorizationStatus {
        case .authorizedWhenInUse, .authorizedAlways:
            proceed()
        case .denied, .restricted:
            finish(location: nil)
        case .notDetermined:
            break
        @unknown default:
            finish(location: nil)
        }
    }

    private func proceed() {
        scanWiFi()

        guard opts.wantsLocation else {
            finish(location: nil)
            return
        }

        // One-shot fix: CoreLocation stops the hardware as soon as it delivers,
        // which is much cheaper than startUpdatingLocation() for a poll this
        // infrequent. Delivered via didUpdateLocations / didFailWithError below.
        lm.requestLocation()
    }

    private func scanWiFi() {
        guard let iface = wifiClient.interface() else { return }

        // CWInterface.ssid is a method on some SDK versions — call with ()
        let rawConnected: String? = iface.ssid()
        var ssids = Set<String>()

        for attempt in 1...3 {
            if let networks = try? iface.scanForNetworks(withSSID: nil) {
                for n in networks {
                    if let s = n.ssid, !s.isEmpty, !s.lowercased().contains("redacted") {
                        ssids.insert(s)
                    }
                }
                if !ssids.isEmpty { break }
            }
            if attempt < 3 { Thread.sleep(forTimeInterval: 1.0) }
        }

        connectedSSID = rawConnected.flatMap {
            $0.isEmpty || $0.lowercased().contains("redacted") ? nil : $0
        }
        if let c = connectedSSID { ssids.insert(c) }

        networks = ssids.sorted()
    }

    // MARK: - CLLocationManagerDelegate

    func locationManager(_ manager: CLLocationManager, didUpdateLocations locations: [CLLocation]) {
        guard let location = locations.last else {
            finish(location: nil)
            return
        }

        guard opts.reverseGeocode else {
            finish(location: location)
            return
        }

        // Reverse geocoding is a network call to Apple and is rate-limited, so a
        // failure here is expected and non-fatal — we still report the coordinates.
        CLGeocoder().reverseGeocodeLocation(location) { [weak self] placemarks, error in
            if let error = error {
                FileHandle.standardError.write("Reverse geocode failed: \(error)\n".data(using: .utf8)!)
            }
            self?.finish(location: location, placemark: placemarks?.first)
        }
    }

    // requestLocation() requires this delegate method to be implemented.
    func locationManager(_ manager: CLLocationManager, didFailWithError error: Error) {
        FileHandle.standardError.write("Location fix failed: \(error)\n".data(using: .utf8)!)
        finish(location: nil)
    }

    // MARK: - Output

    /// Emit whatever has been collected so far. Safe to call from any thread and
    /// any number of times; only the first call produces output.
    func finish(location: CLLocation?, placemark: CLPlacemark? = nil) {
        var obj: [String: Any] = ["networks": networks]
        obj["connected"] = connectedSSID.map { $0 as Any } ?? NSNull()

        if let location = location {
            obj["location"] = locationPayload(location, placemark: placemark)
        } else if opts.wantsLocation {
            obj["location"] = NSNull()
        }

        if writer.write(obj) {
            exit(0)
        }
    }

    private func locationPayload(_ location: CLLocation, placemark: CLPlacemark?) -> [String: Any] {
        var payload: [String: Any] = [
            "latitude": location.coordinate.latitude,
            "longitude": location.coordinate.longitude,
            "timestamp": ISO8601DateFormatter().string(from: location.timestamp),
        ]

        // Negative accuracy means the value is invalid — omit rather than report it.
        if location.horizontalAccuracy >= 0 {
            payload["accuracy"] = location.horizontalAccuracy
        }
        if location.verticalAccuracy >= 0 {
            payload["altitude"] = location.altitude
            payload["vertical_accuracy"] = location.verticalAccuracy
        }

        // "reduced" means the user granted approximate location only (~5km).
        payload["accuracy_authorization"] =
            lm.accuracyAuthorization == .fullAccuracy ? "full" : "reduced"

        if let placemark = placemark {
            if let v = placemark.locality { payload["locality"] = v }
            if let v = placemark.subAdministrativeArea { payload["sub_administrative_area"] = v }
            if let v = placemark.administrativeArea { payload["administrative_area"] = v }
            if let v = placemark.country { payload["country"] = v }
            if let v = placemark.isoCountryCode { payload["iso_country_code"] = v }
            if let v = placemark.name { payload["name"] = v }

            let place = [placemark.locality, placemark.administrativeArea, placemark.country]
                .compactMap { $0 }
                .joined(separator: ", ")
            if !place.isEmpty { payload["place"] = place }
        }

        return payload
    }
}

let options = parseOptions()
let helper = Helper(options: options)

// 30-second global timeout guard. Emits whatever was collected before the stall
// (usually the Wi-Fi scan, minus a location fix that never arrived) rather than
// throwing the whole run away.
DispatchQueue.global().asyncAfter(deadline: .now() + 30) {
    FileHandle.standardError.write("aw-wifi-helper timed out\n".data(using: .utf8)!)
    helper.finish(location: nil)
}

helper.start()
RunLoop.main.run()
