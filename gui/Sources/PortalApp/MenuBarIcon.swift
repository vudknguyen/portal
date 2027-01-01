import AppKit

/// The menu-bar icon: the app icon's mark (a P with a container in its
/// bowl, see gui/Resources/portal-icon.svg) in one colour, as a template
/// image, so macOS tints it for light and dark menu bars. The container is
/// a window cut into the P, its three faces split by thin gaps. While
/// Portal's Docker service is not running the mark is drawn faint.
enum MenuBarIcon {
    static let connected = make(alpha: 1)
    static let disconnected = make(alpha: 0.45)

    /// Points per unit of the icon's 100-unit grid: the P (62 units tall)
    /// comes out 16 points tall, in an 18-point menu bar.
    private static let scale: CGFloat = 16 / 62

    private static func make(alpha: CGFloat) -> NSImage {
        let size = NSSize(width: 16, height: 18)
        let image = NSImage(size: size, flipped: true) { _ in
            guard let context = NSGraphicsContext.current?.cgContext else { return false }
            context.setAlpha(alpha)
            context.beginTransparencyLayer(auxiliaryInfo: nil)
            // The grid's P spans x 26-78, y 20-82: centre it.
            context.translateBy(
                x: (size.width - 52 * scale) / 2 - 26 * scale, y: (size.height - 62 * scale) / 2 - 20 * scale)
            context.scaleBy(x: scale, y: scale)
            context.setFillColor(NSColor.black.cgColor)

            // The P.
            let letter = CGMutablePath()
            letter.move(to: CGPoint(x: 26, y: 20))
            letter.addLine(to: CGPoint(x: 56, y: 20))
            letter.addArc(
                center: CGPoint(x: 56, y: 42), radius: 22, startAngle: -.pi / 2, endAngle: .pi / 2, clockwise: false)
            letter.addLine(to: CGPoint(x: 40, y: 64))
            letter.addLine(to: CGPoint(x: 40, y: 82))
            letter.addLine(to: CGPoint(x: 26, y: 82))
            letter.closeSubpath()
            context.addPath(letter)
            context.fillPath()

            // The container: a hexagon around its centre (56, 42).
            let centre = CGPoint(x: 56, y: 42)
            let corners = [(0.0, -13.0), (11.3, -6.5), (11.3, 6.5), (0.0, 13.0), (-11.3, 6.5), (-11.3, -6.5)]
            func hexagon(_ grow: CGFloat) -> CGPath {
                let path = CGMutablePath()
                path.addLines(between: corners.map { CGPoint(x: centre.x + $0.0 * grow, y: centre.y + $0.1 * grow) })
                path.closeSubpath()
                return path
            }
            // A window in the bowl, a little wider than the container...
            context.setBlendMode(.clear)
            context.addPath(hexagon(1.3))
            context.fillPath()
            // ...the container in it...
            context.setBlendMode(.normal)
            context.addPath(hexagon(1))
            context.fillPath()
            // ...and the edges between its faces, as gaps.
            context.setBlendMode(.clear)
            context.setLineWidth(2.6)
            context.setLineCap(.butt)
            for corner in [corners[5], corners[1], corners[3]] {
                context.move(to: centre)
                context.addLine(to: CGPoint(x: centre.x + corner.0, y: centre.y + corner.1))
            }
            context.strokePath()
            context.endTransparencyLayer()
            return true
        }
        image.isTemplate = true
        image.accessibilityDescription = "Portal"
        return image
    }
}
