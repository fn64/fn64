// Reads audio file paths from stdin, one per line, and prints one JSON object per file:
//   {"path": "...", "seconds": 12.0, "rms": [dBFS per half second], "windows": [{"t": 0.0, "top": [["speech", 0.97], ...]}]}
// Classification is Apple's SoundAnalysis built-in classifier, on-device; nothing leaves the machine.
import AVFoundation
import Foundation
import SoundAnalysis

func emit(_ object: [String: Any]) {
    guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys]),
          let line = String(data: data, encoding: .utf8) else { return }
    print(line)
    fflush(stdout)
}

final class Collector: NSObject, SNResultsObserving {
    var windows: [[String: Any]] = []
    var failure: String?
    func request(_ request: SNRequest, didProduce result: SNResult) {
        guard let result = result as? SNClassificationResult else { return }
        let top = result.classifications.prefix(5).map { [$0.identifier, (Double($0.confidence) * 1000).rounded() / 1000] as [Any] }
        windows.append(["t": result.timeRange.start.seconds, "top": top])
    }
    func request(_ request: SNRequest, didFailWithError error: Error) { failure = "\(error)" }
    func requestDidComplete(_ request: SNRequest) {}
}

func levels(_ url: URL, step: Double) throws -> (Double, [Double]) {
    let file = try AVAudioFile(forReading: url)
    let rate = file.processingFormat.sampleRate
    let chunk = AVAudioFrameCount(rate * step)
    var out: [Double] = []
    guard let buffer = AVAudioPCMBuffer(pcmFormat: file.processingFormat, frameCapacity: chunk) else { return (0, []) }
    while file.framePosition < file.length {
        try file.read(into: buffer, frameCount: chunk)
        guard buffer.frameLength > 0, let data = buffer.floatChannelData?[0] else { break }
        var sum = 0.0
        for i in 0..<Int(buffer.frameLength) { sum += Double(data[i]) * Double(data[i]) }
        let rms = (sum / Double(buffer.frameLength)).squareRoot()
        out.append((max(20 * log10(max(rms, 1e-9)), -120) * 10).rounded() / 10)
    }
    return (Double(file.length) / rate, out)
}

while let path = readLine() {
    let url = URL(fileURLWithPath: path)
    do {
        let (seconds, rms) = try levels(url, step: 0.5)
        let analyzer = try SNAudioFileAnalyzer(url: url)
        let request = try SNClassifySoundRequest(classifierIdentifier: .version1)
        request.windowDuration = CMTime(seconds: 1.5, preferredTimescale: 1000)
        request.overlapFactor = 0.5
        let collector = Collector()
        try analyzer.add(request, withObserver: collector)
        analyzer.analyze()
        if let failure = collector.failure {
            emit(["path": path, "error": failure])
        } else {
            emit(["path": path, "seconds": seconds, "rms": rms, "windows": collector.windows])
        }
    } catch {
        emit(["path": path, "error": "\(error)"])
    }
}
