// Reads one JSON object per line on stdin, {"key": "...", "prompt": "..."}, and prints one JSON object per line:
//   {"key": "...", "label": "title", "confidence": 90}   or   {"key": "...", "error": "..."}
// The label is Apple's on-device language model (Foundation Models) answering into a typed enum; nothing leaves
// the machine. A fresh session per prompt, greedy sampling: the same prompt gives the same label.
import Foundation
import FoundationModels

@Generable
enum ScreenLabel: String, CaseIterable {
    case title, menu, pak_error, game_pak_error, attract_demo, gameplay, logo, error_or_crash, unknown
}

@Generable
struct Verdict {
    var label: ScreenLabel
    @Guide(description: "How sure you are, 0 to 100", .range(0...100))
    var confidence: Int
}

let instructions = """
You label one screen of a Nintendo 64 game from the text read off it and some measurements of the picture. \
The text comes from OCR and is often misspelled or broken. Pick the one label that fits best.
- title: the game's title screen. Its name or logo is in large letters, usually with "Press Start" or "Push Start" and a copyright line. A screen with "Press Start" and a large name is a title screen even when the letters are garbled; "Press Start" alone on a frame with no other game text is also title.
- menu: a menu of choices about playing the game: options, file select, mode select, character select, pause, level select.
- pak_error: anything about the Controller Pak, Memory Pak or Rumble Pak, and any warning that the game cannot be saved: "no Controller Pak found", "Controller Pak not plugged in", "game data cannot be saved", "continue without saving", "you will not be able to save", Controller Pak management menus.
- game_pak_error: a message about the Game Pak (the cartridge): "check your Game Pak", "the Game Pak is not inserted correctly", "this game requires the Expansion Pak", a wrong-cartridge or region message, or the cartridge's own saved data reported corrupt or lost ("save data has been corrupted").
- attract_demo: the game playing itself, or a movie or high-score table shown while waiting at the title screen.
- gameplay: the game being played; the world, characters, a HUD with score, lives or a timer.
- logo: a publisher, developer or engine logo, a legal or licensing notice, or a rating screen shown at start-up.
- error_or_crash: only a program crash or debug dump: an exception report, register values, long hex addresses, "ASSERT", "FATAL ERROR", "unhandled exception". A warning about saving or a missing pak is never a crash; it is pak_error.
- unknown: none of these fit, or there is too little to tell.
Text read off a gameplay frame is often short and noisy. With no text, rely on the measurements and say unknown when they do not decide it.
"""

func emit(_ object: [String: Any]) {
    guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys]),
          let line = String(data: data, encoding: .utf8) else { return }
    print(line)
    fflush(stdout)
}

let model = SystemLanguageModel.default
guard case .available = model.availability else {
    FileHandle.standardError.write(Data("the on-device language model is not available: \(model.availability)\n".utf8))
    exit(2)
}

while let line = readLine() {
    guard let data = line.data(using: .utf8), let request = try? JSONSerialization.jsonObject(with: data) as? [String: String],
          let key = request["key"], let prompt = request["prompt"] else {
        emit(["key": "", "error": "bad request line"])
        continue
    }
    if request["probe"] != nil { emit(["key": key, "ok": true]); continue }
    do {
        let session = LanguageModelSession(instructions: instructions)
        let reply = try await session.respond(to: prompt, generating: Verdict.self, options: GenerationOptions(samplingMode: .greedy))
        emit(["key": key, "label": reply.content.label.rawValue, "confidence": reply.content.confidence])
    } catch {
        emit(["key": key, "error": "\(error)"])
    }
}
