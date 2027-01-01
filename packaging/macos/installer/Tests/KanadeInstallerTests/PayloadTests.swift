import Foundation
import Testing

@testable import KanadeInstaller

struct PayloadFixture {
  let installer: URL
  init(identifier: String) throws {
    installer = FileManager.default.temporaryDirectory
      .appendingPathComponent("Kanade installer \(UUID().uuidString).app")
    let payload = installer.appendingPathComponent("Contents/Helpers/Kanade.app/Contents")
    let resources = installer.appendingPathComponent("Contents/Resources")
    try FileManager.default.createDirectory(at: resources, withIntermediateDirectories: true)
    try PropertyListSerialization.data(
      fromPropertyList: ["name": "Fixture", "terms": "Fixture terms", "terms_sha256": "fixture",
                         "license_url": "https://example.com/license"],
      format: .xml, options: 0
    ).write(to: resources.appendingPathComponent("ModelConsent.plist"))
    try FileManager.default.createDirectory(
      at: payload.appendingPathComponent("MacOS"), withIntermediateDirectories: true)
    try PropertyListSerialization.data(
      fromPropertyList: ["CFBundleIdentifier": identifier], format: .xml, options: 0
    ).write(to: payload.appendingPathComponent("Info.plist"))
    let executable = payload.appendingPathComponent("MacOS/kanade-installer")
    try Data("#!/bin/sh\nexit 99\n".utf8).write(to: executable)
    try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: executable.path)
  }
  func remove() { try? FileManager.default.removeItem(at: installer) }
}

@Test func payloadTravelsInsideTheInstaller() throws {
  let fixture = try PayloadFixture(identifier: "dev.kanade.inputmethod.Kanade")
  defer { fixture.remove() }
  let payload = try InstallerPayload(installer: fixture.installer)
  #expect(payload.application.path.hasPrefix(fixture.installer.path + "/Contents/Helpers/"))
  #expect(
    payload.arguments(uninstall: false, dryRun: true) == [
      "install-macos", "--bundle", payload.application.path, "--dry-run",
    ])
  #expect(payload.arguments(uninstall: true, dryRun: false).last == "--uninstall")
  // A valid-looking identity cannot execute an unsigned payload.
  #expect(payload.run(uninstall: false, dryRun: true) != 99)
  #expect(payload.run(uninstall: false, dryRun: true) != 0)
}

@Test func anotherApplicationCannotBecomeThePayload() throws {
  let fixture = try PayloadFixture(identifier: "com.example.Other")
  defer { fixture.remove() }
  #expect(throws: InstallerFailure.self) { try InstallerPayload(installer: fixture.installer) }
}

@Test func unconfirmedInputSourceGetsItsOwnGuidance() {
  let status = InstallerFailureNotice.inputSourceUnconfirmedStatus
  #expect(status == 75)
  let install = InstallerFailureNotice(status: status, uninstall: false)
  #expect(install.title == "入力ソースの切り替えを確認できませんでした")
  #expect(install.guidance.contains("インストールを始めていません"))
  #expect(install.guidance.contains("停止も置き換えもしていません"))
  #expect(install.guidance.contains("入力メニューでABC"))
  #expect(install.guidance.contains("「インストール」を選びます"))
  #expect(!install.guidance.contains("アンインストール"))
  #expect(!install.guidance.contains("署名"))
  #expect(install.guidance.hasSuffix("終了コード: 75"))
  let uninstall = InstallerFailureNotice(status: status, uninstall: true)
  #expect(uninstall.title == install.title)
  #expect(uninstall.guidance.contains("アンインストールを始めていません"))
  #expect(uninstall.guidance.contains("停止も削除もしていません"))
  #expect(uninstall.guidance.contains("「アンインストール」を選びます"))
}

@Test func otherFailuresKeepTheGeneralGuidance() {
  // A failed signature check, a failed helper, a helper that panicked and a
  // helper that could not be started.
  for status: Int32 in [1, 3, 101, 125] {
    let notice = InstallerFailureNotice(status: status, uninstall: false)
    #expect(notice.title == "処理を完了できませんでした")
    #expect(notice.guidance == "アプリの署名とインストール先を確認してから、やり直してください。終了コード: \(status)")
    #expect(notice == InstallerFailureNotice(status: status, uninstall: true))
  }
}
