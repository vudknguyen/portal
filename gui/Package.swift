// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "PortalApp",
    platforms: [.macOS(.v14)],
    targets: [
        .executableTarget(name: "PortalApp", path: "Sources/PortalApp")
    ]
)
