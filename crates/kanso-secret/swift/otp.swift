// MFA 密钥的加解密：Secure Enclave 里的 P-256 密钥做 ECDH，派生出的密钥用 AES-GCM 加密。
//
// 私钥的访问控制要求“用户在场”，所以解密一定会弹出 Touch ID（或登录密码），由系统保证，程序绕不过去。
// 每次加密都新建一个密钥，只在本机的 Secure Enclave 里有效。用 CryptoKit 而不是钥匙串密钥：
// 后者需要签名团队的 entitlement，ad-hoc 签名的应用用不了。
//
// 密文格式（再做 base64）：1 字节版本 | 2 字节密钥长度（大端）| 密钥的不透明表示 | 64 字节临时公钥 | AES-GCM 密文。

import CryptoKit
import Foundation
import LocalAuthentication

private let version: UInt8 = 1
private let failed = -1
private let denied = -2

private func symmetricKey(_ secret: SharedSecret) -> SymmetricKey {
    secret.hkdfDerivedSymmetricKey(
        using: SHA256.self, salt: Data(), sharedInfo: Data("kanso-otp-v1".utf8), outputByteCount: 32)
}

private func write(_ data: Data, _ out: UnsafeMutablePointer<UInt8>, _ capacity: Int) -> Int {
    guard data.count <= capacity else { return failed }
    data.copyBytes(to: out, count: data.count)
    return data.count
}

@_cdecl("kanso_otp_available")
public func kansoOtpAvailable() -> Bool {
    SecureEnclave.isAvailable
}

@_cdecl("kanso_otp_seal")
public func kansoOtpSeal(
    _ input: UnsafePointer<UInt8>, _ length: Int, _ out: UnsafeMutablePointer<UInt8>, _ capacity: Int
) -> Int {
    guard
        let access = SecAccessControlCreateWithFlags(
            nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, [.privateKeyUsage, .userPresence], nil)
    else { return failed }
    do {
        let key = try SecureEnclave.P256.KeyAgreement.PrivateKey(accessControl: access)
        let ephemeral = P256.KeyAgreement.PrivateKey()
        let shared = try ephemeral.sharedSecretFromKeyAgreement(with: key.publicKey)
        let box = try AES.GCM.seal(Data(bytes: input, count: length), using: symmetricKey(shared))
        let blob = key.dataRepresentation
        var data = Data([version, UInt8(blob.count >> 8), UInt8(blob.count & 0xff)])
        data.append(blob)
        data.append(ephemeral.publicKey.rawRepresentation)
        data.append(box.combined!)
        return write(data.base64EncodedData(), out, capacity)
    } catch {
        return failed
    }
}

@_cdecl("kanso_otp_context_new")
public func kansoOtpContextNew() -> UnsafeMutableRawPointer {
    Unmanaged.passRetained(LAContext()).toOpaque()
}

/// 关闭正在显示的验证框；可以在任意线程调用。
@_cdecl("kanso_otp_context_cancel")
public func kansoOtpContextCancel(_ context: UnsafeMutableRawPointer) {
    Unmanaged<LAContext>.fromOpaque(context).takeUnretainedValue().invalidate()
}

@_cdecl("kanso_otp_context_free")
public func kansoOtpContextFree(_ context: UnsafeMutableRawPointer) {
    Unmanaged<LAContext>.fromOpaque(context).release()
}

/// 阻塞到用户确认或取消。
@_cdecl("kanso_otp_open")
public func kansoOtpOpen(
    _ context: UnsafeMutableRawPointer, _ input: UnsafePointer<UInt8>, _ length: Int,
    _ reason: UnsafePointer<CChar>, _ out: UnsafeMutablePointer<UInt8>, _ capacity: Int
) -> Int {
    guard let data = Data(base64Encoded: Data(bytes: input, count: length)),
        data.count > 3, data[0] == version
    else { return failed }
    let blobEnd = 3 + (Int(data[1]) << 8) + Int(data[2])
    guard data.count > blobEnd + 64 else { return failed }
    let authentication = Unmanaged<LAContext>.fromOpaque(context).takeUnretainedValue()
    authentication.localizedReason = String(cString: reason)
    do {
        let key = try SecureEnclave.P256.KeyAgreement.PrivateKey(
            dataRepresentation: data[3..<blobEnd], authenticationContext: authentication)
        let peer = try P256.KeyAgreement.PublicKey(rawRepresentation: data[blobEnd..<blobEnd + 64])
        let shared: SharedSecret
        do {
            shared = try key.sharedSecretFromKeyAgreement(with: peer)
        } catch {
            return denied
        }
        let box = try AES.GCM.SealedBox(combined: data[(blobEnd + 64)...])
        return write(try AES.GCM.open(box, using: symmetricKey(shared)), out, capacity)
    } catch {
        return failed
    }
}
