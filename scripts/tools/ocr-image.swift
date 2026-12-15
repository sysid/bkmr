// ocr-image <image>: print the text macOS Vision recognizes in an image, one line per text line.
//
// Used by `bkmr-image-note`, which compiles it once with swiftc into
// ${XDG_CACHE_HOME:-~/.cache}/bkmr-image-note/ocr-image (interpreting it with `swift` costs ~30 s
// per call, the compiled binary ~1.5 s). Prints nothing for an image without text; exits 1 if
// the image cannot be read or Vision fails.
import AppKit
import Vision

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("ocr-image: \(message)\n".utf8))
    exit(1)
}

guard CommandLine.arguments.count == 2 else { fail("usage: ocr-image <image>") }
let path = CommandLine.arguments[1]

guard let image = NSImage(contentsOfFile: path) else { fail("cannot read image: \(path)") }
var rect = NSRect(origin: .zero, size: image.size)
guard let cgImage = image.cgImage(forProposedRect: &rect, context: nil, hints: nil) else {
    fail("cannot decode image: \(path)")
}

let request = VNRecognizeTextRequest()
request.recognitionLevel = .accurate
request.usesLanguageCorrection = true
do {
    try VNImageRequestHandler(cgImage: cgImage).perform([request])
} catch {
    fail("Vision failed: \(error)")
}
for observation in request.results ?? [] {
    if let line = observation.topCandidates(1).first?.string { print(line) }
}
