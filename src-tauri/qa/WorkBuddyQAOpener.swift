import AppKit
import Foundation

private let loginHosts: Set<String> = [
    "www.workbuddy.cn", "www.codebuddy.cn", "login.codebuddy.cn", "copilot.tencent.com",
]

private func officialPage(_ bytes: Data) -> URL? {
    guard !bytes.isEmpty, bytes.count <= 8192,
          let address = String(data: bytes, encoding: .utf8),
          !address.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
          let parts = URLComponents(string: address), parts.scheme == "https",
          parts.port == nil || parts.port == 443, parts.user == nil, parts.password == nil,
          parts.fragment == nil, let host = parts.host, loginHosts.contains(host) else { return nil }
    return parts.url
}

private func authorize(
    input: FileHandle,
    open: (URL) -> Bool
) -> Int32 {
    do {
        var bytes = Data()
        while bytes.count < 8193 {
            guard let chunk = try input.read(upToCount: 8193 - bytes.count), !chunk.isEmpty else { break }
            bytes.append(chunk)
        }
        guard let url = officialPage(bytes) else { return 2 }
        return open(url) ? 0 : 3
    } catch {
        return 2
    }
}

#if WORKBUDDY_QA_OPENER_TEST
// The test binary substitutes the workspace callback; it opens no browser.
let examples = [
    ("https://www.workbuddy.cn/fixture?state=synthetic-private", true),
    ("https://www.codebuddy.cn/fixture", true),
    ("https://login.codebuddy.cn:443/fixture", true),
    ("https://copilot.tencent.com/fixture", true),
    ("https://www.workbuddy.ai/fixture", false),
    ("https://www.workbuddy.cn.invalid/fixture", false),
    ("https://www.workbuddy.cn@evil.invalid/fixture", false),
    ("https://user@www.workbuddy.cn/fixture", false),
    ("https://www.workbuddy.cn:8443/fixture", false),
    ("http://www.workbuddy.cn/fixture", false),
    ("https://www.workbuddy.cn/fixture#fragment", false),
    ("https://www.workbuddy.cn/fixture\n", false),
    ("file:///tmp/test", false),
]
for (value, valid) in examples {
    precondition((officialPage(Data(value.utf8)) != nil) == valid)
}
func fixture(_ value: String, _ open: (URL) -> Bool) -> Int32 {
    let pair = Pipe()
    pair.fileHandleForWriting.write(Data(value.utf8))
    pair.fileHandleForWriting.closeFile()
    return authorize(input: pair.fileHandleForReading, open: open)
}
let allowed = examples[0].0
precondition(fixture(allowed) { $0.absoluteString == allowed } == 0)
let encoded = "https://www.workbuddy.cn/fixture?state=fixture%2B%2F%3D%26&next=%2F"
precondition(fixture(encoded) { $0.absoluteString == encoded } == 0)
precondition(fixture(allowed) { _ in false } == 3)
precondition(fixture(examples[4].0) { _ in preconditionFailure() } == 2)
precondition(officialPage(Data(repeating: 97, count: 8193)) == nil)
print("PASS 13 URL cases, length bound, accepted/refused open and rejection before dispatch; no browser opened")
#else
guard CommandLine.arguments.count == 1 else { exit(2) }
// READY contains no sensitive material. The URL is read from a private pipe only.
FileHandle.standardOutput.write(Data("READY\n".utf8))
exit(authorize(input: .standardInput) { NSWorkspace.shared.open($0) })
#endif
