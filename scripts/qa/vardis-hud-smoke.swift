// Only run by utm-smoke.sh in the locked, dedicated test guest. The window
// underneath the overlay belongs to this test process. No game is launched.
import AppKit
import ApplicationServices

var restoreDisplay: (() -> Void)?
func fail(_ reason: String) -> Never {
    restoreDisplay?()
    fputs("[Flight overlay] \(reason)\n", stderr)
    exit(1)
}

let args = CommandLine.arguments
guard ["macos-test-03", "macos-test-03.local"].contains(ProcessInfo.processInfo.hostName),
      FileManager.default.fileExists(atPath: "/tmp/alidade-visual-qa.lock"),
      (2...3).contains(args.count), let pid = pid_t(args[1]), pid > 0,
      let vardis = NSRunningApplication(processIdentifier: pid),
      vardis.bundleIdentifier == "com.infiquetra.vardis",
      vardis.executableURL?.lastPathComponent == "vardis",
      AXIsProcessTrusted() else { fail("expected the locked guest and a verified Vardis process") }

let mode = args.count == 3 ? args[2] : "hud"
guard ["hud", "validation", "steady"].contains(mode) else { fail("unknown verification pass") }
let multibox = mode != "hud"
func settle(_ seconds: Double) {
    let end = Date().addingTimeInterval(seconds)
    guard let app = NSApp else {
        RunLoop.main.run(until: end)
        return
    }
    while Date() < end {
        if let event = app.nextEvent(matching: .any, until: end, inMode: .default, dequeue: true) {
            app.sendEvent(event)
        }
        app.updateWindows()
    }
}

func waitFor(_ description: String, _ test: () -> Bool) {
    let until = Date().addingTimeInterval(6)
    while !test() {
        guard Date() < until else { fail("timed out waiting for \(description)") }
        settle(0.1)
    }
}

func attribute(_ element: AXUIElement, _ key: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, key as CFString, &value) == .success else { return nil }
    return value
}

func children(_ element: AXUIElement) -> [AXUIElement] {
    attribute(element, "AXChildren") as? [AXUIElement] ?? []
}

func labelCount(_ element: AXUIElement, depth: Int = 0) -> Int {
    if attribute(element, "AXRole") as? String == "AXStaticText",
       let text = attribute(element, "AXValue") as? String, !text.isEmpty {
        return 1
    }
    guard depth < 5 else { return 0 }
    return children(element).reduce(0) { $0 + labelCount($1, depth: depth + 1) }
}

let target = AXUIElementCreateApplication(pid)
func guestInput(_ owner: NSRunningApplication, _ args: [String], tool: String = "guest-native") {
    guard let path = owner.executableURL?.path else { fail("missing input target") }
    let click = Process()
    click.executableURL = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".local/bin/" + tool)
    click.arguments = ["--pid", String(owner.processIdentifier), "--executable", path] + args
    let output = Pipe()
    click.standardOutput = output
    do { try click.run() } catch { fail("\(tool) unavailable") }
    waitFor("guest click") { !click.isRunning }
    guard click.terminationStatus == 0 else {
        let result = output.fileHandleForReading.readDataToEndOfFile()
        let error = (try? JSONSerialization.jsonObject(with: result) as? [String:Any])?["error"] as? String
        fail("guest click failed \(error ?? "unknown")")
    }
}

func choose(_ title: String) {
    guard let extra = attribute(target, "AXExtrasMenuBar"),
          CFGetTypeID(extra) == AXUIElementGetTypeID(),
          let menu = children(extra as! AXUIElement).first else { fail("no Vardis tray menu") }
    // tray-icon installs the menu only on a mouse click over the button.
    var point = CGPoint.zero
    var size = CGSize.zero
    guard let pos = attribute(menu, "AXPosition"), let dims = attribute(menu, "AXSize"),
          CFGetTypeID(pos) == AXValueGetTypeID(), CFGetTypeID(dims) == AXValueGetTypeID(),
          AXValueGetValue(pos as! AXValue, .cgPoint, &point),
          AXValueGetValue(dims as! AXValue, .cgSize, &size),
          size.width > 0, size.height > 0 else { fail("unbounded tray") }
    guestInput(vardis, ["click", String(Int(point.x + size.width/2)), String(Int(point.y + size.height/2))])
    settle(0.4)
    var item: AXUIElement?
    waitFor(title) {
        item = children(menu).flatMap(children).first { attribute($0, "AXTitle") as? String == title }
        return item != nil
    }
    guard let item, AXUIElementPerformAction(item, "AXPress" as CFString) == .success else {
        fail("could not select \(title)")
    }
    settle(0.6)
}

func panel(width: CGFloat = 240) -> (id: Int, bounds: CGRect)? {
    let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                          kCGNullWindowID) as? [[String: Any]] ?? []
    let matches = list.filter {
        $0[kCGWindowOwnerPID as String] as? pid_t == pid &&
        $0[kCGWindowLayer as String] as? Int == NSWindow.Level.statusBar.rawValue
    }
    guard matches.count == 1, let info = matches.first,
          let id = info[kCGWindowNumber as String] as? Int,
          let raw = info[kCGWindowBounds as String] as? [String: Any],
          let rect = CGRect(dictionaryRepresentation: raw as CFDictionary),
          rect.size == (multibox ? CGSize(width: width*4, height: width*9/16+44)
                                : CGSize(width: 360, height: 56)) else { return nil }
    return (id, rect)
}

func panelLog(_ passthrough: Bool) -> Bool {
    guard let log = try? String(contentsOfFile: "app.log", encoding: .utf8),
          let last = log.split(separator: "\n").last(where: { $0.contains("[UI] HUD panel style=") })
    else { return false }
    return last.contains("style=128 behavior=273 level=25 passthrough=\(passthrough) key=false")
}

func capture(_ name: String, width: CGFloat = 240) {
    guard let visible = panel(width: width) else { fail("no visible panel") }
    let shot = Process()
    shot.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
    shot.arguments = ["-xo", "-l", String(visible.id), name + ".png"]
    do { try shot.run() } catch { fail("panel capture unavailable") }
    shot.waitUntilExit()
    guard shot.terminationStatus == 0 else { fail("failed panel capture") }
}

// Process time delta, expressed as a percentage of one logical core.
func cpuSeconds() -> Double {
    var usage = rusage_info_v2()
    let result = withUnsafeMutablePointer(to: &usage) {
        $0.withMemoryRebound(to: rusage_info_t?.self, capacity: 1) {
            proc_pid_rusage(pid, RUSAGE_INFO_V2, $0)
        }
    }
    guard result == 0 else { fail("cannot measure Vardis CPU") }
    // These counters are Mach ticks. On Apple Silicon one tick need not
    // equal one nanosecond.
    var scale = mach_timebase_info_data_t()
    guard mach_timebase_info(&scale) == 0, scale.denom > 0 else { fail("no Mach timebase") }
    return Double(usage.ri_user_time + usage.ri_system_time)
        * Double(scale.numer) / Double(scale.denom) / 1_000_000_000
}

guard let root = (attribute(target, "AXWindows") as? [AXUIElement])?.first else {
    fail("missing dock window")
}
// guest-native limits pointer coordinates to 1920x1200. Use a temporary
// guest display mode and explicitly restore the original even on failure.
let display = CGMainDisplayID()
if CGDisplayBounds(display).width > 1920 {
    var config: CGDisplayConfigRef?
    guard let originalMode = CGDisplayCopyDisplayMode(display),
          let modes = CGDisplayCopyAllDisplayModes(display, nil) as? [CGDisplayMode],
          let mode = modes.first(where: { $0.width == 1920 && $0.height == 1080 }),
          CGBeginDisplayConfiguration(&config) == .success,
          CGConfigureDisplayWithDisplayMode(config, display, mode, nil) == .success,
          CGCompleteDisplayConfiguration(config, .forAppOnly) == .success else {
        fail("guest has no compatible temporary display mode")
    }
    restoreDisplay = {
        guard CGDisplaySetDisplayMode(display, originalMode, nil) == .success else {
            fputs("[HUD] failed to restore guest display\n", stderr)
            exit(2)
        }
    }
    settle(1)
}
func control(_ title: String, in node: AXUIElement, depth: Int = 0) -> AXUIElement? {
    if attribute(node, "AXTitle") as? String == title || attribute(node, "AXDescription") as? String == title {
        return node
    }
    if depth < 18 {
        for child in children(node) {
            if let match = control(title, in: child, depth: depth+1) { return match }
        }
    }
    return nil
}

func resizeStrip(_ width: Int) {
    guard let item = control("\(width) px", in: root),
          AXUIElementPerformAction(item, "AXPress" as CFString) == .success else {
        fail("missing thumbnail width control \(width)")
    }
    waitFor("four resized previews") { panel(width: CGFloat(width)) != nil }
    settle(0.6)
}

func stripWindow() -> AXUIElement? {
    (attribute(target, "AXWindows") as? [AXUIElement])?.first {
        attribute($0,"AXTitle") as? String == "Vardis Magnetic Dock Strip"
    }
}

// Only the application can count successful submissions. Use its
// monotonic timestamps, not the polling interval or the number of log lines.
func submissions() -> [(frames: Int, time: Double)] {
    let log = (try? String(contentsOfFile: "app.log", encoding: .utf8)) ?? ""
    return log.split(separator: "\n").compactMap { row in
        guard row.contains("[DEMO] multibox IOSurface submissions frames="),
              row.contains("clients=4 width=240 panels=1 elapsed_us="),
              let start = row.range(of: "frames=")?.upperBound,
              let frames = Int(row[start...].prefix(while: { $0.isNumber })),
              let end = row.range(of: "elapsed_us=")?.upperBound,
              let micros = Double(row[end...].prefix(while: { $0.isNumber })) else { return nil }
        return (frames, micros / 1_000_000)
    }
}

var labels = 0
if multibox {
    choose("Toggle Multibox Strip")
    waitFor("four previews") { panel() != nil && !submissions().isEmpty }
    resizeStrip(160)
    capture("multibox-\(mode)-resized", width: 160)
    resizeStrip(320)
    resizeStrip(240)
    guard let strip = stripWindow(), labelCount(strip) >= 4 else { fail("missing pilot labels") }
    choose("Toggle Multibox Strip")
    waitFor("strip teardown") {
        let log = (try? String(contentsOfFile: "app.log", encoding: .utf8)) ?? ""
        return panel() == nil && log.contains("[UI] multibox streams and panels closed")
    }
    let previous = submissions().count
    choose("Toggle Multibox Strip")
    waitFor("reopened preview streams") { panel() != nil && submissions().count > previous }
    guard let reopened = stripWindow() else { fail("no reopened strip") }
    labels = labelCount(reopened)
    guard labels >= 4 else { fail("pilot labels disappeared") }
} else {
    choose("Toggle HUD Pill")
    waitFor("click-through panel") { panel() != nil && panelLog(true) }
    choose("Toggle HUD Layout Mode")
    waitFor("interactive panel") { panelLog(false) }
    let windows = attribute(target, "AXWindows") as? [AXUIElement] ?? []
    guard let hud = windows.first(where: { attribute($0, "AXTitle") as? String == "Vardis HUD" }),
          labelCount(hud) >= 2 else { fail("missing native panel labels") }
    capture("hud-layout")
    guard let editing = panel() else { fail("missing interactive panel") }
    let startX = Int(editing.bounds.midX)
    let startY = Int(editing.bounds.midY)
    guestInput(vardis, ["drag", String(startX), String(startY), String(startX-60), String(startY+12), "0.35"])
    settle(0.6)
    guard let moved = panel(), moved.bounds.minX < editing.bounds.minX - 20 else {
        fail("layout mode did not move the pill")
    }
    choose("Toggle HUD Layout Mode")
    waitFor("return to flight") { panelLog(true) }
    labels = labelCount(hud)
}
guard let original = panel(), AXUIElementSetAttributeValue(root, "AXMinimized" as CFString,
                                                          kCFBooleanTrue) == .success else {
    fail("could not minimize dock")
}
waitFor("minimized dock") { attribute(root, "AXMinimized") as? Bool == true }

final class ClickTarget: NSView {
    var clicks = 0
    var rightClicks = 0
    override func mouseDown(with event: NSEvent) { clicks += 1 }
    override func rightMouseDown(with event: NSEvent) { rightClicks += 1 }
}
let app = NSApplication.shared
app.setActivationPolicy(.regular)
app.finishLaunching()
let window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 800, height: 600),
                      styleMask: [.titled, .resizable], backing: .buffered, defer: false)
let surface = ClickTarget(frame: window.contentView!.bounds)
window.contentView = surface
// native-input checks that the center of its own window is the mouse
// target. Place that center under the pill for a windowed right click.
let center = NSPoint(x: original.bounds.midX, y: CGDisplayBounds(display).height - original.bounds.midY)
window.setFrame(NSRect(x: center.x-150, y: center.y-40, width: 300, height: 80), display: true)
window.collectionBehavior = .fullScreenPrimary
window.makeKeyAndOrderFront(nil)
app.activate(ignoringOtherApps: true)
settle(0.6)
if !app.isActive { guestInput(.current, ["focus"]) }
let own = ProcessInfo.processInfo.processIdentifier
func focused() -> Bool { NSWorkspace.shared.frontmostApplication?.processIdentifier == own }
waitFor("dummy focus") { focused() && window.isKeyWindow }
var steals = 0
let activation = NSWorkspace.shared.notificationCenter.addObserver(
    forName: NSWorkspace.didActivateApplicationNotification, object: nil, queue: .main
) { note in
    if let other = note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication,
       other.processIdentifier != own { steals += 1 }
}
if !multibox {
    guard original.bounds.contains(CGPoint(x: window.frame.midX,
        y: CGDisplayBounds(display).height - window.frame.midY)), panel()?.id == original.id else {
        fail("dummy center outside the pill")
    }
    guestInput(.current, ["--event", "click", "--code", "1", "--seconds", "0.05"], tool: "native-input")
    waitFor("right click under the pill") { surface.rightClicks == 1 && focused() }
}
var entered = false
let full = NotificationCenter.default.addObserver(forName: NSWindow.didEnterFullScreenNotification,
    object: window, queue: .main) { _ in entered = true }
window.toggleFullScreen(nil)
waitFor("native fullscreen Space") { entered && window.isOnActiveSpace && focused() }
settle(1)
guard let overlay = panel(), overlay.id == original.id else { fail("lost panel in fullscreen") }
if multibox {
    var resignations = 0
    let keyObserver = NotificationCenter.default.addObserver(
        forName: NSWindow.didResignKeyNotification, object: window, queue: .main
    ) { _ in resignations += 1 }
    defer { NotificationCenter.default.removeObserver(keyObserver) }
    capture("multibox-\(mode)-strip")
    // The guest pointer driver requires its target to be frontmost. Use
    // the verified panel's own native Accessibility buttons so the dummy
    // remains frontmost, and require each action to change the panel set.
    func strips() -> [AXUIElement] {
        let all = attribute(target, "AXWindows") as? [AXUIElement] ?? []
        return all.filter { attribute($0, "AXTitle") as? String == "Vardis Magnetic Dock Strip" }
    }
    for (action, count) in [("Detach", 2), ("Snap", 1)] {
        guard let item = strips().compactMap({ control(action, in: $0) }).first,
              AXUIElementPerformAction(item, "AXPress" as CFString) == .success else {
            fail("missing \(action) control")
        }
        waitFor(action) { strips().count == count && (count != 1 || panel() != nil) }
        guard focused(), window.isKeyWindow, window.isOnActiveSpace, steals == 0 else {
            fail("strip control took focus")
        }
    }
    guard let snapped = panel() else { fail("no reassembled strip") }
    // Count only complete groups presented to the Metal surface. A group
    // summary is logged every 15 submissions at the default frame rate.
    let initial = submissions().count
    waitFor("steady four-client rendering") { submissions().count > initial }
    guard let before = submissions().last, focused(), window.isKeyWindow, window.isOnActiveSpace,
          attribute(root, "AXMinimized") as? Bool == true else { fail("unexpected start state") }
    let start = ProcessInfo.processInfo.systemUptime
    let cpuStart = cpuSeconds()
    settle(10.2)
    let used = cpuSeconds() - cpuStart
    let seconds = ProcessInfo.processInfo.systemUptime - start
    let percent = used * 100 / seconds
    print("\(mode) CPU=\(percent)% (\(used) processor seconds over \(seconds)s)")
    guard used > 0, seconds >= 10, percent.isFinite else { fail("invalid CPU sample") }
    if mode == "steady" && percent >= 5 { fail("four-stream steady-state CPU \(percent)%") }
    guard let after = submissions().last, after.time > before.time else { fail("missing frame samples") }
    let frames = after.frames - before.frames
    let elapsed = after.time - before.time
    let fps = Double(frames) / elapsed
    print("\(mode) clients=4 submitted=\(frames) elapsed=\(elapsed)s fps=\(fps)")
    guard frames >= 150, abs(fps - 15) < 0.25,
          attribute(root, "AXMinimized") as? Bool == true,
          focused(), window.isKeyWindow, window.isOnActiveSpace, steals == 0,
          resignations == 0, panel()?.id == snapped.id else { fail("submission cadence, focus or panel changed") }
    print("\(mode) widths=240/160/320/240 close/reopen=true fullscreen=true labels=\(labels) detach/snap=true steals=\(steals) keyResignations=\(resignations)")
} else {
    capture("hud-flight")
    for n in 1...3 {
        guard focused(), window.isKeyWindow, window.isOnActiveSpace, panel()?.id == original.id else {
            fail("unexpected target before click")
        }
        let x = Int(overlay.bounds.minX + overlay.bounds.width * CGFloat(n) / 4)
        let y = Int(overlay.bounds.midY)
        guestInput(.current, ["click", String(x), String(y)])
        waitFor("click on the dummy window") { surface.clicks == n }
        guard focused(), window.isKeyWindow, steals == 0 else {
            fail("dummy lost focus")
        }
    }
    settle(1)
    let start = ProcessInfo.processInfo.systemUptime
    func ticks() -> Int {
        let log = (try? String(contentsOfFile: "app.log", encoding: .utf8)) ?? ""
        return log.split(separator: "\n").filter { $0.contains("[UI] tray status derived") }.count
    }
    let before = ticks()
    let cpuStart = cpuSeconds()
    settle(10)
    let used = cpuSeconds() - cpuStart
    let duration = ProcessInfo.processInfo.systemUptime - start
    let percent = used * 100 / duration
    guard used >= 0, percent < 2 else { fail("HUD-only CPU \(percent)%") }
    let updates = ticks() - before
    guard updates > 1, attribute(root, "AXMinimized") as? Bool == true else { fail("no minimized updates") }
    guard steals == 0, focused(), panel()?.id == original.id, panelLog(true) else {
        fail("final panel state or focus changed")
    }
    print("style=128 behavior=273 level=25 labels=\(labels) layout=off/on/off moved=true fullscreen=true left=\(surface.clicks) right=\(surface.rightClicks) steals=\(steals) updates=\(updates)")
    print("minimized CPU \(percent)% (\(used) processor seconds in \(duration) wall seconds)")
}
window.toggleFullScreen(nil)
settle(1)
restoreDisplay?()
