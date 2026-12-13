import AppKit
import ApplicationServices
import CoreGraphics
import Foundation

// This helper only inspects a single, explicitly identified Vardis window.
func fail(_ message: String) -> Never {
    fputs("vardis-ax-capture: \(message)\n", stderr)
    exit(1)
}

struct Options {
    let command: String
    var pid: pid_t?
    var json = false
    var boundsOut: String?
    var press: String?
}

func options() -> Options {
    let args = Array(CommandLine.arguments.dropFirst())
    guard let command = args.first, command == "windows" || command == "tree" else {
        fail("usage: windows|tree --app Vardis [--pid PID] [--json|--bounds-out PATH] [--press LABEL]")
    }
    var result = Options(command: command)
    var app: String?
    var index = 1
    while index < args.count {
        let arg = args[index]
        if arg == "--json" && command == "windows" {
            result.json = true
        } else if ["--app", "--pid", "--bounds-out", "--press"].contains(arg), index + 1 < args.count {
            index += 1
            switch arg {
            case "--app": app = args[index]
            case "--pid":
                guard let pid = Int32(args[index]), pid > 0 else { fail("invalid PID") }
                result.pid = pid
            case "--bounds-out":
                guard command == "tree", !args[index].isEmpty else { fail("invalid bounds output") }
                result.boundsOut = args[index]
            case "--press":
                guard command == "tree", !args[index].isEmpty else { fail("missing test control") }
                result.press = args[index]
            default: break
            }
        } else { fail("invalid or incomplete argument: \(arg)") }
        index += 1
    }
    guard app == "Vardis" else { fail("--app must be Vardis") }
    if result.press != nil {
        guard result.pid != nil,
              ["macos-test-03", "macos-test-03.local"].contains(ProcessInfo.processInfo.hostName)
        else { fail("control checks require a specific process in macos-test-03") }
    }
    return result
}

struct Window {
    let id: Int
    let pid: pid_t
    let rect: CGRect
    let scale: Double
}

func displayScale(_ rect: CGRect) -> Double {
    var count: UInt32 = 0
    guard CGGetActiveDisplayList(0, nil, &count) == .success, count > 0 else {
        fail("cannot enumerate displays")
    }
    var displays = [CGDirectDisplayID](repeating: 0, count: Int(count))
    guard CGGetActiveDisplayList(count, &displays, &count) == .success else {
        fail("cannot enumerate displays")
    }
    let display = displays.prefix(Int(count)).max { a, b in
        let x = CGDisplayBounds(a).intersection(rect)
        let y = CGDisplayBounds(b).intersection(rect)
        return (x.isNull ? 0 : x.width * x.height) < (y.isNull ? 0 : y.width * y.height)
    }
    guard let display, CGDisplayBounds(display).intersects(rect), CGDisplayBounds(display).width > 0 else {
        fail("window does not intersect an active display")
    }
    guard let screen = NSScreen.screens.first(where: {
        ($0.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value == display
    }), screen.backingScaleFactor > 0 else {
        fail("cannot determine the window display's backing scale")
    }
    return Double(screen.backingScaleFactor)
}

func targetWindow(_ selectedPID: pid_t?) -> Window {
    guard let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] else {
        fail("cannot enumerate windows")
    }
    var candidates: [(Int, pid_t, CGRect)] = []
    for info in list {
        guard let pid = (info[kCGWindowOwnerPID as String] as? NSNumber)?.int32Value,
              selectedPID == nil || selectedPID == pid,
              let app = NSRunningApplication(processIdentifier: pid),
              app.executableURL?.lastPathComponent == "vardis",
              let bundleURL = app.bundleURL, let bundle = Bundle(url: bundleURL),
              bundle.bundleIdentifier == "com.infiquetra.vardis",
              bundle.object(forInfoDictionaryKey: "CFBundleName") as? String == "Vardis",
              (info[kCGWindowLayer as String] as? NSNumber)?.intValue == 0,
              let id = (info[kCGWindowNumber as String] as? NSNumber)?.intValue,
              let bounds = info[kCGWindowBounds as String] as? [String: Any],
              let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary), rect.width > 0, rect.height > 0 else { continue }
        candidates.append((id, pid, rect))
    }
    guard candidates.count == 1, let (id, pid, rect) = candidates.first else {
        fail("expected exactly one on-screen Vardis window, found \(candidates.count)")
    }
    return Window(id: id, pid: pid, rect: rect, scale: displayScale(rect))
}

func attribute(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
    var value: CFTypeRef?
    return AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success ? value : nil
}

func frame(_ element: AXUIElement) -> CGRect? {
    guard let pos = attribute(element, kAXPositionAttribute), CFGetTypeID(pos) == AXValueGetTypeID(),
          let size = attribute(element, kAXSizeAttribute), CFGetTypeID(size) == AXValueGetTypeID() else { return nil }
    var point = CGPoint.zero
    var dimensions = CGSize.zero
    guard AXValueGetValue(pos as! AXValue, .cgPoint, &point),
          AXValueGetValue(size as! AXValue, .cgSize, &dimensions) else { return nil }
    return CGRect(origin: point, size: dimensions)
}

func sameFrame(_ a: CGRect, _ b: CGRect) -> Bool {
    abs(a.minX - b.minX) < 2 && abs(a.minY - b.minY) < 2 &&
    abs(a.width - b.width) < 2 && abs(a.height - b.height) < 2
}

func designRole(_ role: String) -> String {
    switch role {
    case "AXStaticText": return "statictext"
    case "AXButton": return "button"
    case "AXCheckBox": return "checkbox"
    case "AXRadioButton": return "radio"
    case "AXTextField", "AXTextArea", "AXSearchField": return "textinput"
    case "AXComboBox", "AXPopUpButton": return "combobox"
    case "AXSlider": return "slider"
    case "AXTab": return "tab"
    case "AXLink": return "link"
    case "AXImage": return "icon"
    default: return role
    }
}

func tree(_ window: Window, boundsOut: String?, press: String?) {
    guard AXIsProcessTrusted() else { fail("Accessibility permission is required") }
    let app = AXUIElementCreateApplication(window.pid)
    // AppKit may ignore either hint. The first children query activates
    // AccessKit asynchronously and can still return only window controls.
    for name in ["AXEnhancedUserInterface", "AXManualAccessibility"] {
        _ = AXUIElementSetAttributeValue(app, name as CFString, kCFBooleanTrue)
    }
    func matchedWindow() -> AXUIElement? {
        let windows = attribute(app, kAXWindowsAttribute) as? [AXUIElement] ?? []
        let matches = windows.filter { frame($0).map { sameFrame($0, window.rect) } ?? false }
        return matches.count == 1 ? matches.first : nil
    }
    if let root = matchedWindow() { _ = attribute(root, kAXChildrenAttribute) }
    _ = attribute(app, kAXFocusedUIElementAttribute)
    var lines: [String] = []
    var elements: [[String: Any]] = []
    var visited: [AXUIElement] = []
    var matches: [AXUIElement] = []
    var hasWidgetLabel = false
    func visit(_ node: AXUIElement, _ depth: Int) {
        guard depth <= 100, lines.count < 10000, !visited.contains(where: { CFEqual($0, node) }) else { return }
        visited.append(node)
        let role = attribute(node, kAXRoleAttribute) as? String ?? "AXUnknown"
        let label = [kAXTitleAttribute, kAXDescriptionAttribute, kAXValueAttribute].lazy
            .compactMap { attribute(node, $0) as? String }
            .first { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty } ?? ""
        let clean = label.replacingOccurrences(of: "\n", with: " ")
        lines.append(String(repeating: "  ", count: depth) + role + (clean.isEmpty ? "" : ": \(clean)"))
        let subrole = attribute(node, kAXSubroleAttribute) as? String ?? ""
        let chrome = ["AXCloseButton", "AXMinimizeButton", "AXZoomButton", "AXFullScreenButton"]
        if depth > 0, !chrome.contains(subrole), let rect = frame(node),
           rect.width > 0, rect.height > 0, rect.intersects(window.rect) {
            if !clean.isEmpty && !designRole(role).hasPrefix("AX") { hasWidgetLabel = true }
            if clean == press { matches.append(node) }
            let relative = rect.intersection(window.rect).offsetBy(dx: -window.rect.minX, dy: -window.rect.minY)
            elements.append(["id": clean.isEmpty ? "element-\(lines.count)" : clean, "role": designRole(role),
                             "bounds": ["x": relative.minX, "y": relative.minY, "width": relative.width, "height": relative.height]])
        }
        for child in (attribute(node, kAXChildrenAttribute) as? [AXUIElement] ?? []) { visit(child, depth + 1) }
    }
    for _ in 0..<12 {
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.25))
        lines.removeAll()
        elements.removeAll()
        visited.removeAll()
        matches.removeAll()
        hasWidgetLabel = false
        if let root = matchedWindow() { visit(root, 0) }
        if elements.count > 15 && hasWidgetLabel && (press == nil || !matches.isEmpty) { break }
    }
    guard elements.count > 15 && hasWidgetLabel else {
        fail("expected labeled app content and >15 bounded elements, got \(elements.count)")
    }
    if let path = boundsOut {
        let output: [String: Any] = ["viewport": ["width": window.rect.width, "height": window.rect.height], "elements": elements]
        do {
            let data = try JSONSerialization.data(withJSONObject: output, options: [.prettyPrinted, .sortedKeys])
            try data.write(to: URL(fileURLWithPath: path), options: .atomic)
        } catch { fail("cannot write bounds: \(error)") }
    }
    if let press {
        guard matches.count == 1,
              AXUIElementPerformAction(matches[0], kAXPressAction as CFString) == .success
        else { fail("expected one actionable control: \(press), found \(matches.count)") }
    }
    print(lines.joined(separator: "\n"))
}

let args = options()
if args.command == "tree" && !AXIsProcessTrusted() { fail("Accessibility permission is required") }
let window = targetWindow(args.pid)
if args.command == "tree" {
    tree(window, boundsOut: args.boundsOut, press: args.press)
} else if args.json {
    let output: [String: Any] = ["wid": window.id, "pid": window.pid, "width": window.rect.width, "height": window.rect.height, "backing_scale": window.scale]
    guard let data = try? JSONSerialization.data(withJSONObject: output, options: [.sortedKeys]), let text = String(data: data, encoding: .utf8) else { fail("cannot encode window metadata") }
    print(text)
} else {
    print(window.id)
}
