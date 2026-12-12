// Draw the Finder icon at each resolution in the macOS icon set.
import AppKit

func drawIcon() {
    let panel = NSBezierPath(
        roundedRect: NSRect(x: 100, y: 100, width: 824, height: 824),
        xRadius: 184, yRadius: 184)
    NSGradient(starting: NSColor(white: 0.09, alpha: 1), ending: NSColor(white: 0.24, alpha: 1))!
        .draw(in: panel, angle: 90)
    let type: [NSAttributedString.Key: Any] = [
        .font: NSFont.systemFont(ofSize: 400, weight: .black), .foregroundColor: NSColor.white,
    ]
    let text = NSAttributedString(string: "NT", attributes: type)
    text.draw(at: NSPoint(x: (1024 - text.size().width) / 2, y: 350))

    let cable = NSBezierPath()
    cable.move(to: NSPoint(x: 294, y: 336))
    cable.curve(
        to: NSPoint(x: 730, y: 336), controlPoint1: NSPoint(x: 340, y: 150),
        controlPoint2: NSPoint(x: 684, y: 150))
    let mint = NSColor(srgbRed: 0.24, green: 0.93, blue: 0.76, alpha: 1)
    mint.setStroke()
    cable.lineWidth = 42
    cable.stroke()
    for x in [294, 730] {
        let jack = NSBezierPath(ovalIn: NSRect(x: x - 52, y: 284, width: 104, height: 104))
        NSColor.black.setFill()
        jack.fill()
        jack.lineWidth = 34
        jack.stroke()
    }
}

for size in [16, 32, 128, 256, 512] {
    for scale in [1, 2] {
        let pixels = size * scale
        let bitmap = NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: pixels, pixelsHigh: pixels,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: bitmap)
        let factor = CGFloat(pixels) / 1024
        NSGraphicsContext.current!.cgContext.scaleBy(x: factor, y: factor)
        drawIcon()
        NSGraphicsContext.current = nil
        let suffix = scale == 2 ? "@2x" : ""
        let file = "icon_\(size)x\(size)\(suffix).png"
        let url = URL(fileURLWithPath: CommandLine.arguments[1]).appendingPathComponent(file)
        try bitmap.representation(using: .png, properties: [:])!.write(to: url)
    }
}
