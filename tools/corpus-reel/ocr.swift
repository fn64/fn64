// Reads image paths from stdin, one per line, and prints one JSON object per image:
//   {"path": "...", "lines": [{"text": "...", "conf": 0.9, "x": 0.1, "y": 0.2, "w": 0.3, "h": 0.05}]}
// Text recognition is Apple's Vision framework, on-device; nothing leaves the machine.
import Foundation
import ImageIO
import Vision

func emit(_ object: [String: Any]) {
    guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys]),
          let line = String(data: data, encoding: .utf8) else { return }
    print(line)
    fflush(stdout)
}

while let path = readLine() {
    guard let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: path) as CFURL, nil),
          let image = CGImageSourceCreateImageAtIndex(source, 0, nil) else {
        emit(["path": path, "error": "cannot read image"])
        continue
    }
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.usesLanguageCorrection = false
    do {
        try VNImageRequestHandler(cgImage: image, options: [:]).perform([request])
    } catch {
        emit(["path": path, "error": "\(error)"])
        continue
    }
    var lines: [[String: Any]] = []
    for observation in request.results ?? [] {
        guard let best = observation.topCandidates(1).first else { continue }
        let box = observation.boundingBox
        lines.append(["text": best.string, "conf": Double(best.confidence), "x": Double(box.minX), "y": Double(1 - box.maxY),
                      "w": Double(box.width), "h": Double(box.height)])
    }
    emit(["path": path, "lines": lines])
}
