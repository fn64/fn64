// Apple Vision, on-device, for the grid's frame analysis. Nothing leaves the machine.
//
//   vision features            stdin: image paths, one per line. Prints one JSON object per image:
//                              {"path", "fp": base64 of the image feature print (float32),
//                               "attention": 16x16 attention-saliency grid (row-major from the top, sums to 1),
//                               "aesthetics": overall score (-1..1), "utility": bool}
//   vision neighbours K MAXD   stdin: JSON lines {"id", "group", "fp"}. For each id prints its K nearest other-group
//                              ids within MAXD: {"id", "near": [[id, distance]]}. Distance is the feature print's L2.
//   vision distance A B        prints the feature-print distance between two images.
import Accelerate
import Foundation
import ImageIO
import Vision

func emit(_ object: [String: Any]) {
    guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys]),
          let line = String(data: data, encoding: .utf8) else { return }
    print(line)
    fflush(stdout)
}

func load(_ path: String) -> CGImage? {
    guard let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: path) as CFURL, nil) else { return nil }
    return CGImageSourceCreateImageAtIndex(source, 0, nil)
}

func floats(_ data: Data) -> [Float] {
    data.withUnsafeBytes { Array($0.bindMemory(to: Float.self)) }
}

func grid(_ buffer: CVPixelBuffer, size: Int) -> [Double] {
    CVPixelBufferLockBaseAddress(buffer, .readOnly)
    defer { CVPixelBufferUnlockBaseAddress(buffer, .readOnly) }
    let w = CVPixelBufferGetWidth(buffer), h = CVPixelBufferGetHeight(buffer)
    let stride = CVPixelBufferGetBytesPerRow(buffer) / MemoryLayout<Float>.size
    guard let base = CVPixelBufferGetBaseAddress(buffer)?.assumingMemoryBound(to: Float.self) else { return [] }
    var cells = [Double](repeating: 0, count: size * size)
    for y in 0..<h {
        for x in 0..<w {
            cells[(y * size / h) * size + x * size / w] += Double(max(base[y * stride + x], 0))
        }
    }
    let total = cells.reduce(0, +)
    return total > 0 ? cells.map { ($0 / total * 10000).rounded() / 10000 } : cells
}

func features() {
    while let path = readLine() {
        guard let image = load(path) else { emit(["path": path, "error": "cannot read image"]); continue }
        let print = VNGenerateImageFeaturePrintRequest()
        let attention = VNGenerateAttentionBasedSaliencyImageRequest()
        let aesthetics = VNCalculateImageAestheticsScoresRequest()
        do {
            try VNImageRequestHandler(cgImage: image, options: [:]).perform([print, attention, aesthetics])
        } catch {
            emit(["path": path, "error": "\(error)"]); continue
        }
        guard let fp = print.results?.first, let att = attention.results?.first else { emit(["path": path, "error": "no result"]); continue }
        emit(["path": path, "fp": fp.data.base64EncodedString(), "attention": grid(att.pixelBuffer, size: 16),
              "aesthetics": Double(aesthetics.results?.first?.overallScore ?? 0),
              "utility": aesthetics.results?.first?.isUtility ?? false])
    }
}

func neighbours(k: Int, maxDistance: Float) {
    struct Item { let id: String; let group: String; let fp: [Float] }
    var items: [Item] = []
    while let line = readLine() {
        guard let object = try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any],
              let id = object["id"] as? String, let group = object["group"] as? String,
              let b64 = object["fp"] as? String, let data = Data(base64Encoded: b64) else { continue }
        items.append(Item(id: id, group: group, fp: floats(data)))
    }
    for a in items {
        var found: [(String, Float)] = []
        for b in items where b.group != a.group && b.fp.count == a.fp.count {
            var diff = [Float](repeating: 0, count: a.fp.count)
            vDSP_vsub(b.fp, 1, a.fp, 1, &diff, 1, vDSP_Length(a.fp.count))
            var sum: Float = 0
            vDSP_svesq(diff, 1, &sum, vDSP_Length(diff.count))
            let d = sum.squareRoot()
            if d <= maxDistance { found.append((b.id, d)) }
        }
        found.sort { $0.1 < $1.1 }
        emit(["id": a.id, "near": found.prefix(k).map { [$0.0, Double(($0.1 * 10000).rounded() / 10000)] }])
    }
}

func distance(_ a: String, _ b: String) -> Int32 {
    guard let x = load(a), let y = load(b) else { FileHandle.standardError.write(Data("cannot read image\n".utf8)); return 1 }
    var prints: [VNFeaturePrintObservation] = []
    for image in [x, y] {
        let request = VNGenerateImageFeaturePrintRequest()
        guard (try? VNImageRequestHandler(cgImage: image, options: [:]).perform([request])) != nil, let fp = request.results?.first else {
            FileHandle.standardError.write(Data("feature print failed\n".utf8)); return 1
        }
        prints.append(fp)
    }
    var d: Float = 0
    do { try prints[0].computeDistance(&d, to: prints[1]) } catch { FileHandle.standardError.write(Data("\(error)\n".utf8)); return 1 }
    print(d)
    return 0
}

let args = Array(CommandLine.arguments.dropFirst())
switch args.first {
case "features": features()
case "neighbours" where args.count == 3:
    guard let k = Int(args[1]), let d = Float(args[2]) else { exit(2) }
    neighbours(k: k, maxDistance: d)
case "distance" where args.count == 3: exit(distance(args[1], args[2]))
default:
    FileHandle.standardError.write(Data("usage: vision features | neighbours K MAXD | distance A B\n".utf8))
    exit(2)
}
