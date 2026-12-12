use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use aws_lc_rs::aead::{
    AES_128_GCM, Aad, BoundKey, CHACHA20_POLY1305, OpeningKey, SealingKey, UnboundKey,
};
use aws_lc_rs::cipher::{
    AES_128, DecryptingKey as CipherDecryptingKey, DecryptionContext,
    EncryptingKey as CipherEncryptingKey, EncryptionContext, UnboundCipherKey,
};
use bytes::BytesMut;
use rand::{Rng, RngExt};
use shake::Shake128;
use shake::digest::{ExtendableOutput, Update};
use tokio::io::AsyncWriteExt;

use super::fnv1a::Fnv1aHasher;
use super::md5::{compute_md5, create_chacha_key};
use super::nonce::{SingleUseNonce, VmessNonceSequence};
use super::vmess_stream::{ReadHeaderInfo, VmessStream};
use crate::address::{Address, NetLocation, ResolvedLocation};
use crate::async_stream::{AsyncMessageStream, AsyncStream};
use crate::client_proxy_selector::ClientProxySelector;
use crate::h2mux::{MUX_DESTINATION_HOST, MUX_DESTINATION_PORT, handle_h2mux_session};
use crate::resolver::Resolver;
use crate::stream_reader::StreamReader;
use crate::tcp::tcp_handler::{
    TcpClientHandler, TcpClientSetupResult, TcpServerHandler, TcpServerSetupResult,
};
use crate::util::{allocate_vec, write_all};
use crate::uuid_util::parse_uuid;
use crate::v2node::is_mux_cool;
use crate::xudp::XudpMessageStream;

const TAG_LEN: usize = 16;
pub(super) const AUTH_ID_TIME_WINDOW_SECS: u64 = 120;

pub(super) fn unix_time_secs(time: SystemTime) -> std::io::Result<u64> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(|_| std::io::Error::other("system clock is before the Unix epoch"))
}

fn random_auth_id_timestamp() -> std::io::Result<u64> {
    let now = unix_time_secs(crate::clock::now()?)?;
    Ok(rand::rng().random_range(
        now.saturating_sub(AUTH_ID_TIME_WINDOW_SECS)..=now.saturating_add(AUTH_ID_TIME_WINDOW_SECS),
    ))
}

// VMess protocol command types
const COMMAND_TCP: u8 = 1;
const COMMAND_UDP: u8 = 2;
const COMMAND_MUX: u8 = 3; // MUX/XUDP mode

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DataCipher {
    Any,
    Aes128Gcm,
    ChaCha20Poly1305,
    None,
}

impl TryFrom<&str> for DataCipher {
    type Error = std::io::Error;

    fn try_from(name: &str) -> Result<Self, Self::Error> {
        Ok(match name {
            "" | "any" => DataCipher::Any,
            "aes-128-gcm" => DataCipher::Aes128Gcm,
            "chacha20-poly1305" | "chacha20-ietf-poly1305" => DataCipher::ChaCha20Poly1305,
            "none" => DataCipher::None,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unsupported VMess cipher: {name}"),
                ));
            }
        })
    }
}

/// The VMess command key of a user id (16 UUID bytes) and the AES key that decrypts the
/// user's AEAD auth IDs.
/// xray `RequestOptionAuthenticatedLength`: chunk sizes are sealed with
/// `KDF16(request body key, "auth_len")` and the chunk nonce sequence of the request body IV, in
/// both directions (`EncodeResponseBody` and the client's `DecodeResponseBody` both use the
/// request IV).
fn authenticated_length_keys(
    cipher: DataCipher,
    request_key: &[u8],
    request_iv: &[u8],
) -> std::io::Result<(
    OpeningKey<VmessNonceSequence>,
    SealingKey<VmessNonceSequence>,
)> {
    let length_key = super::sha2::kdf(request_key, &[b"auth_len"]);
    let (algorithm, key): (&'static aws_lc_rs::aead::Algorithm, Vec<u8>) = match cipher {
        DataCipher::Aes128Gcm => (&AES_128_GCM, length_key[..16].to_vec()),
        DataCipher::ChaCha20Poly1305 => (
            &CHACHA20_POLY1305,
            create_chacha_key(&length_key[..16]).to_vec(),
        ),
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "authenticated length requires an AEAD security",
            ));
        }
    };
    let unbound = || {
        UnboundKey::new(algorithm, &key)
            .map_err(|_| std::io::Error::other("invalid VMess length key"))
    };
    Ok((
        OpeningKey::new(unbound()?, VmessNonceSequence::new(request_iv)),
        SealingKey::new(unbound()?, VmessNonceSequence::new(request_iv)),
    ))
}

pub(crate) fn vmess_user_keys(user_id: &[u8]) -> ([u8; 16], CipherDecryptingKey) {
    let mut user_id_bytes = user_id.to_vec();
    user_id_bytes.extend(b"c48619fe-8f02-49e0-b9e9-edf763e17e21");
    let instruction_key: [u8; 16] = compute_md5(&user_id_bytes);
    let derived_key = super::sha2::kdf(&instruction_key, &[b"AES Auth ID Encryption"]);
    let unbound_key = UnboundCipherKey::new(&AES_128, &derived_key[0..16]).unwrap();
    (
        instruction_key,
        CipherDecryptingKey::ecb(unbound_key).unwrap(),
    )
}

/// Decrypts an AEAD auth ID with one user's key: its timestamp when the checksum matches.
pub(crate) fn open_auth_id(key: &CipherDecryptingKey, auth_id: &[u8; 16]) -> Option<u64> {
    let mut block = *auth_id;
    key.decrypt(&mut block, DecryptionContext::None).ok()?;
    let checksum = super::crc32::crc32c(&block[0..12]);
    (checksum == u32::from_be_bytes(block[12..16].try_into().unwrap()))
        .then(|| u64::from_be_bytes(block[0..8].try_into().unwrap()))
}

/// Who may use a VMess inbound.
enum VmessAuth {
    /// The one configured user.
    Single {
        instruction_key: [u8; 16],
        aead_decrypting_key: Box<CipherDecryptingKey>,
    },
    /// A v2node user table: the auth ID is matched against every user, as xray does.
    Table(Arc<crate::v2node::UserTable>),
}

pub struct VmessTcpServerHandler {
    data_cipher: DataCipher,
    auth: VmessAuth,
    udp_enabled: bool,
    proxy_selector: Arc<ClientProxySelector>,
    resolver: Arc<dyn Resolver>,
}

impl std::fmt::Debug for VmessTcpServerHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmessTcpServerHandler")
            .field("data_cipher", &self.data_cipher)
            .field("udp_enabled", &self.udp_enabled)
            .finish_non_exhaustive()
    }
}

impl VmessTcpServerHandler {
    pub fn new(
        cipher_name: &str,
        user_id: &str,
        udp_enabled: bool,
        proxy_selector: Arc<ClientProxySelector>,
        resolver: Arc<dyn Resolver>,
    ) -> std::io::Result<Self> {
        let (instruction_key, aead_decrypting_key) = vmess_user_keys(&parse_uuid(user_id)?);
        Ok(Self {
            data_cipher: DataCipher::try_from(cipher_name)?,
            auth: VmessAuth::Single {
                instruction_key,
                aead_decrypting_key: Box::new(aead_decrypting_key),
            },
            udp_enabled,
            proxy_selector,
            resolver,
        })
    }

    /// A v2node inbound: users come from the table (security "auto": any data cipher the
    /// client asks for), UDP and XUDP are enabled, and each connection is admitted and
    /// metered for its user.
    pub(crate) fn with_table(
        table: Arc<crate::v2node::UserTable>,
        proxy_selector: Arc<ClientProxySelector>,
        resolver: Arc<dyn Resolver>,
    ) -> Self {
        Self {
            data_cipher: DataCipher::Any,
            auth: VmessAuth::Table(table),
            udp_enabled: true,
            proxy_selector,
            resolver,
        }
    }
}

#[async_trait]
impl TcpServerHandler for VmessTcpServerHandler {
    async fn setup_server_stream(
        &self,
        mut server_stream: Box<dyn AsyncStream>,
    ) -> std::io::Result<TcpServerSetupResult> {
        let mut stream_reader = StreamReader::new_with_buffer_size(8192);

        let mut cert_hash = [0u8; 16];
        stream_reader
            .read_slice_into(&mut server_stream, &mut cert_hash)
            .await?;

        let peer = server_stream.peer_addr();
        let (instruction_key, mut user) = match &self.auth {
            VmessAuth::Single {
                instruction_key,
                aead_decrypting_key,
            } => {
                let time_secs = open_auth_id(aead_decrypting_key, &cert_hash).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "AEAD authentication failed: checksum mismatch",
                    )
                })?;
                super::replay::admit(*instruction_key, cert_hash, time_secs)?;
                (*instruction_key, None)
            }
            VmessAuth::Table(table) => {
                let mut found = None;
                let user = table.find_scan(peer.map(|p| p.ip()), |user| {
                    let Some(secret) = user.vmess_secret() else {
                        return false;
                    };
                    match open_auth_id(&secret.auth, &cert_hash) {
                        Some(time) => {
                            found = Some((secret.cmd_key, time));
                            true
                        }
                        None => false,
                    }
                });
                let (Some(user), Some((cmd_key, time))) = (user, found) else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid user: VMess auth ID matches no user",
                    ));
                };
                table.vmess_replay.admit(cmd_key, cert_hash, time)?;
                (cmd_key, Some(user))
            }
        };
        let result = self
            .finish_server_handshake(
                server_stream,
                stream_reader,
                cert_hash,
                instruction_key,
                &mut user,
            )
            .await?;
        match user {
            Some(user) => Ok(crate::v2node::meter_setup_result(result, user.admit(peer)?)),
            None => Ok(result),
        }
    }
}

impl VmessTcpServerHandler {
    /// Everything after the auth ID: the request header, the response keys and the result.
    async fn finish_server_handshake(
        &self,
        mut server_stream: Box<dyn AsyncStream>,
        mut stream_reader: StreamReader,
        cert_hash: [u8; 16],
        instruction_key: [u8; 16],
        user: &mut Option<Arc<crate::v2node::UserHandle>>,
    ) -> std::io::Result<TcpServerSetupResult> {
        let table_user = user.is_some();
        let peer = server_stream.peer_addr();
        let mut encrypted_payload_length = [0u8; 18];
        stream_reader
            .read_slice_into(&mut server_stream, &mut encrypted_payload_length)
            .await?;

        let mut nonce = [0u8; 8];
        stream_reader
            .read_slice_into(&mut server_stream, &mut nonce)
            .await?;

        let header_length_aead_key = super::sha2::kdf(
            &instruction_key,
            &[b"VMess Header AEAD Key_Length", &cert_hash, &nonce],
        );

        let header_length_nonce = super::sha2::kdf(
            &instruction_key,
            &[b"VMess Header AEAD Nonce_Length", &cert_hash, &nonce],
        );

        // TODO: don't unwrap
        let unbound_key = UnboundKey::new(&AES_128_GCM, &header_length_aead_key[0..16]).unwrap();

        let mut opening_key = OpeningKey::new(
            unbound_key,
            SingleUseNonce::new(&header_length_nonce[0..12]),
        );

        if opening_key
            .open_in_place(Aad::from(&cert_hash), &mut encrypted_payload_length)
            .is_err()
        {
            return Err(std::io::Error::other(
                "failed to open encrypted header length",
            ));
        }

        let payload_length = u16::from_be_bytes(encrypted_payload_length[0..2].try_into().unwrap());

        let header_aead_key = super::sha2::kdf(
            &instruction_key,
            &[b"VMess Header AEAD Key", &cert_hash, &nonce],
        );

        let header_nonce = super::sha2::kdf(
            &instruction_key,
            &[b"VMess Header AEAD Nonce", &cert_hash, &nonce],
        );

        let mut encrypted_header = allocate_vec(payload_length as usize + TAG_LEN);

        stream_reader
            .read_slice_into(&mut server_stream, &mut encrypted_header)
            .await?;

        // TODO: don't unwrap
        let unbound_key = UnboundKey::new(&AES_128_GCM, &header_aead_key[0..16]).unwrap();

        let mut opening_key =
            OpeningKey::new(unbound_key, SingleUseNonce::new(&header_nonce[0..12]));

        if opening_key
            .open_in_place(Aad::from(&cert_hash), &mut encrypted_header)
            .is_err()
        {
            return Err(std::io::Error::other("failed to open encrypted header"));
        }

        encrypted_header.truncate(payload_length as usize);
        let mut header_reader = AeadHeaderReader {
            server_stream,
            decrypted_header: encrypted_header,
            cursor: 0,
        };

        let mut fnv_hasher = Fnv1aHasher::new();

        // Read fixed 38-byte header first
        let mut fixed_header = [0u8; 38];
        header_reader.read_slice_into(&mut fixed_header)?;
        fnv_hasher.write(&fixed_header);

        if fixed_header[0] != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Invalid version {}", fixed_header[0]),
            ));
        }

        let command = fixed_header[37];

        log::info!("VMess command: {}", command);

        // For MUX/XUDP command (0x03), there is NO destination in the VMess header
        // Destinations come in XUDP frames themselves
        let remote_location = if command == COMMAND_MUX {
            // Use a placeholder address for XUDP - actual destinations come from XUDP frames
            log::info!(
                "VMess MUX/XUDP: No destination in VMess header (destinations come in XUDP frames)"
            );
            NetLocation::new(Address::Ipv4(Ipv4Addr::new(0, 0, 0, 0)), 0)
        } else {
            // For TCP/UDP commands, read port (2 bytes) and address
            let mut port_and_addr_type = [0u8; 3];
            header_reader.read_slice_into(&mut port_and_addr_type)?;
            fnv_hasher.write(&port_and_addr_type);

            let port = u16::from_be_bytes(port_and_addr_type[0..2].try_into().unwrap());

            match port_and_addr_type[2] {
                1 => {
                    // 4 byte ipv4 address
                    let mut address_bytes = [0u8; 4];
                    header_reader.read_slice_into(&mut address_bytes)?;
                    fnv_hasher.write(&address_bytes);

                    let v4addr = Ipv4Addr::new(
                        address_bytes[0],
                        address_bytes[1],
                        address_bytes[2],
                        address_bytes[3],
                    );
                    NetLocation::new(Address::Ipv4(v4addr), port)
                }
                2 => {
                    // domain name
                    let mut domain_name_len = [0u8; 1];
                    header_reader.read_slice_into(&mut domain_name_len)?;
                    fnv_hasher.write(&domain_name_len);

                    let mut domain_name_bytes = allocate_vec(domain_name_len[0] as usize);
                    header_reader.read_slice_into(&mut domain_name_bytes)?;
                    fnv_hasher.write(&domain_name_bytes);

                    let address_str = match std::str::from_utf8(&domain_name_bytes) {
                        Ok(s) => s,
                        Err(e) => {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!("Failed to decode address: {e}"),
                            ));
                        }
                    };

                    // Although this is supposed to be a hostname, some clients will pass
                    // ipv4 and ipv6 addresses as well, so parse it rather than directly
                    // using Address:Hostname enum.
                    NetLocation::new(Address::from(address_str)?, port)
                }
                3 => {
                    // 16 byte ipv6 address
                    let mut address_bytes = [0u8; 16];
                    header_reader.read_slice_into(&mut address_bytes)?;
                    fnv_hasher.write(&address_bytes);

                    let v6addr = Ipv6Addr::new(
                        u16::from_be_bytes(address_bytes[0..2].try_into().unwrap()),
                        u16::from_be_bytes(address_bytes[2..4].try_into().unwrap()),
                        u16::from_be_bytes(address_bytes[4..6].try_into().unwrap()),
                        u16::from_be_bytes(address_bytes[6..8].try_into().unwrap()),
                        u16::from_be_bytes(address_bytes[8..10].try_into().unwrap()),
                        u16::from_be_bytes(address_bytes[10..12].try_into().unwrap()),
                        u16::from_be_bytes(address_bytes[12..14].try_into().unwrap()),
                        u16::from_be_bytes(address_bytes[14..16].try_into().unwrap()),
                    );

                    NetLocation::new(Address::Ipv6(v6addr), port)
                }
                invalid_type => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Invalid address type: {invalid_type}"),
                    ));
                }
            }
        };

        let margin_len: u8 = fixed_header[35] >> 4;
        log::debug!("VMess margin_len: {}, command: {}", margin_len, command);
        if margin_len > 0 {
            let mut margin_bytes = allocate_vec(margin_len as usize).into_boxed_slice();
            header_reader.read_slice_into(&mut margin_bytes)?;
            fnv_hasher.write(&margin_bytes);
        }

        let mut check_bytes = [0u8; 4];
        header_reader.read_slice_into(&mut check_bytes)?;

        let expected_check_value = u32::from_be_bytes(check_bytes[0..4].try_into().unwrap());
        let actual_check_value = fnv_hasher.finish();
        if expected_check_value != actual_check_value {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Bad VMess header checksum",
            ));
        }

        let server_stream = header_reader.into_stream();

        let data_encryption_iv: &[u8] = &fixed_header[1..17];
        let data_encryption_key: &[u8] = &fixed_header[17..33];
        let response_authentication_v = fixed_header[33];
        let option = fixed_header[34];

        if option & 0x01 != 0x01 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Standard format data stream was not requested",
            ));
        }

        // xray `RequestOptionAuthenticatedLength`: chunk sizes are sealed with their own key.
        let authenticated_length = option & 0x10 == 0x10;

        let enable_chunk_masking = option & 0x04 == 0x04;
        let enable_global_padding = option & 0x08 == 0x08;

        if enable_global_padding && !enable_chunk_masking {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Global padding cannot be enabled without chunk masking",
            ));
        }

        // the developer docs have incorrect values for the data type,
        // see headers.pb.go in v2ray-core for the correct values.
        let requested_data_cipher = match fixed_header[35] & 0b1111 {
            1 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Unsupported aes-128-cfb data cipher requested",
                ));
            }
            3 => DataCipher::Aes128Gcm,
            4 => DataCipher::ChaCha20Poly1305,
            // xray's inbound (as v2node builds it) only accepts the two AEAD securities:
            // `none` (5) and `zero` (6) are unknown security types there.
            5 if table_user => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unknown security type: none",
                ));
            }
            5 => DataCipher::None,
            unknown_cipher_type => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Unknown requested cipher: {unknown_cipher_type}"),
                ));
            }
        };

        if self.data_cipher != DataCipher::Any && requested_data_cipher != self.data_cipher {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Server only allows {:?} but client requested {:?}",
                    self.data_cipher, requested_data_cipher
                ),
            ));
        }

        let response_header: [u8; 4] = [
            response_authentication_v,
            0, // option
            0, // command
            0, // command length
        ];

        // AEAD mode only - use SHA256 for response header keys
        let mut truncated_iv = [0u8; 16];
        let mut truncated_key = [0u8; 16];
        truncated_iv.copy_from_slice(&super::sha2::compute_sha256(data_encryption_iv)[0..16]);
        truncated_key.copy_from_slice(&super::sha2::compute_sha256(data_encryption_key)[0..16]);
        let response_header_iv = truncated_iv;
        let response_header_key = truncated_key;

        let unbound_keys = match requested_data_cipher {
            // TODO: stop unwrapping
            DataCipher::Aes128Gcm => {
                // key is 16 bytes
                Some((
                    UnboundKey::new(&AES_128_GCM, data_encryption_key).unwrap(),
                    UnboundKey::new(&AES_128_GCM, &response_header_key).unwrap(),
                ))
            }
            DataCipher::ChaCha20Poly1305 => {
                // key is 32 bytes
                Some((
                    UnboundKey::new(&CHACHA20_POLY1305, &create_chacha_key(data_encryption_key))
                        .unwrap(),
                    UnboundKey::new(&CHACHA20_POLY1305, &create_chacha_key(&response_header_key))
                        .unwrap(),
                ))
            }
            DataCipher::None => None,
            DataCipher::Any => unreachable!(),
        };

        let mut length_keys = if authenticated_length {
            Some(authenticated_length_keys(
                requested_data_cipher,
                data_encryption_key,
                data_encryption_iv,
            )?)
        } else {
            None
        };

        let data_keys = if let Some((unbound_opening_key, unbound_sealing_key)) = unbound_keys {
            let opening_key = OpeningKey::new(
                unbound_opening_key,
                VmessNonceSequence::new(data_encryption_iv),
            );
            let sealing_key = SealingKey::new(
                unbound_sealing_key,
                VmessNonceSequence::new(&response_header_iv),
            );
            Some((opening_key, sealing_key))
        } else {
            None
        };

        let (read_length_shake_reader, write_length_shake_reader) = if enable_chunk_masking {
            let mut request_hasher = Shake128::default();
            request_hasher.update(data_encryption_iv);
            let request_reader = request_hasher.finalize_xof();

            let mut response_hasher = Shake128::default();
            response_hasher.update(&response_header_iv);
            let response_reader = response_hasher.finalize_xof();

            (Some(request_reader), Some(response_reader))
        } else {
            (None, None)
        };

        // store the response header as prefix bytes to read when we are streaming.
        // writing the response header immediately without reading causes Surge to fail with
        // "Got short header" error.
        // AEAD mode only
        let response_header_length_aead_key =
            super::sha2::kdf(&response_header_key, &[b"AEAD Resp Header Len Key"]);
        let response_header_length_nonce =
            super::sha2::kdf(&response_header_iv, &[b"AEAD Resp Header Len IV"]);

        let mut encrypted_response_header = [0u8; 2 + TAG_LEN + 4 + TAG_LEN];

        // we know the size of response_header already.
        encrypted_response_header[1] = 4;

        // TODO: don't unwrap
        let unbound_key =
            UnboundKey::new(&AES_128_GCM, &response_header_length_aead_key[0..16]).unwrap();
        let mut sealing_key = SealingKey::new(
            unbound_key,
            SingleUseNonce::new(&response_header_length_nonce[0..12]),
        );
        let tag = sealing_key
            .seal_in_place_separate_tag(Aad::empty(), &mut encrypted_response_header[0..2])
            .unwrap();
        encrypted_response_header[2..2 + TAG_LEN].copy_from_slice(tag.as_ref());

        let response_header_aead_key =
            super::sha2::kdf(&response_header_key, &[b"AEAD Resp Header Key"]);
        let response_header_nonce =
            super::sha2::kdf(&response_header_iv, &[b"AEAD Resp Header IV"]);
        let unbound_key = UnboundKey::new(&AES_128_GCM, &response_header_aead_key[0..16]).unwrap();
        let mut sealing_key = SealingKey::new(
            unbound_key,
            SingleUseNonce::new(&response_header_nonce[0..12]),
        );

        encrypted_response_header[2 + TAG_LEN..2 + TAG_LEN + 4].copy_from_slice(&response_header);

        let tag = sealing_key
            .seal_in_place_separate_tag(
                Aad::empty(),
                &mut encrypted_response_header[2 + TAG_LEN..2 + TAG_LEN + 4],
            )
            .unwrap();
        encrypted_response_header[2 + TAG_LEN + 4..].copy_from_slice(tag.as_ref());

        let prefix_bytes = BytesMut::from(&encrypted_response_header[..]);

        // xray: command mux is a Mux.Cool session ("v1.mux.cool"), and so is a TCP request
        // to "v1.mux.cool" (the mux server matches the address). Each sub-connection is
        // admitted and metered on its own; taking the user keeps the VMess connection out.
        if (command == COMMAND_MUX || (command == COMMAND_TCP && is_mux_cool(&remote_location)))
            && let Some(user) = user.take()
        {
            let mut vmess_stream = VmessStream::new(
                server_stream,
                false,
                data_keys,
                read_length_shake_reader,
                write_length_shake_reader,
                enable_global_padding,
                Some(prefix_bytes),
                None,
            );
            if let Some(keys) = length_keys.take() {
                vmess_stream.set_authenticated_length(keys);
            }
            let unparsed_data = stream_reader.unparsed_data();
            if !unparsed_data.is_empty() {
                vmess_stream.feed_initial_read_data(unparsed_data)?;
            }
            let context = crate::v2node::MuxContext {
                peer,
                selector: self.proxy_selector.clone(),
                resolver: self.resolver.clone(),
                udp_only: false,
            };
            return Ok(crate::v2node::mux_session(
                Box::new(vmess_stream),
                Vec::new(),
                user,
                context,
            ));
        }

        match command {
            COMMAND_TCP => {
                // Check for h2mux magic destination
                if !table_user
                    && let Address::Hostname(host) = remote_location.address()
                    && host == MUX_DESTINATION_HOST
                    && remote_location.port() == MUX_DESTINATION_PORT
                {
                    // Create VMess stream with response header for h2mux
                    let mut vmess_stream = VmessStream::new(
                        server_stream,
                        false,
                        data_keys,
                        read_length_shake_reader,
                        write_length_shake_reader,
                        enable_global_padding,
                        Some(prefix_bytes),
                        None,
                    );
                    if let Some(keys) = length_keys.take() {
                        vmess_stream.set_authenticated_length(keys);
                    }

                    let unparsed_data = stream_reader.unparsed_data();
                    if !unparsed_data.is_empty() {
                        vmess_stream.feed_initial_read_data(unparsed_data)?;
                    }

                    let proxy_selector = self.proxy_selector.clone();
                    let resolver = self.resolver.clone();
                    let udp_enabled = self.udp_enabled;

                    return Ok(TcpServerSetupResult::Session(Box::pin(async move {
                        if let Err(e) = handle_h2mux_session(
                            Box::new(vmess_stream),
                            None, // initial data already fed to vmess_stream
                            udp_enabled,
                            proxy_selector,
                            resolver,
                        )
                        .await
                        {
                            log::debug!("VMess h2mux session ended: {}", e);
                        }
                    })));
                }

                let mut vmess_stream = VmessStream::new(
                    server_stream,
                    false, // is_udp = false
                    data_keys,
                    read_length_shake_reader,
                    write_length_shake_reader,
                    enable_global_padding,
                    Some(prefix_bytes),
                    None,
                );
                if let Some(keys) = length_keys.take() {
                    vmess_stream.set_authenticated_length(keys);
                }

                let unparsed_data = stream_reader.unparsed_data();
                if !unparsed_data.is_empty() {
                    vmess_stream.feed_initial_read_data(unparsed_data)?;
                }

                let server_stream = Box::new(vmess_stream);

                Ok(TcpServerSetupResult::TcpForward {
                    remote_location,
                    stream: server_stream,
                    // Wait until there is data to send the response header.
                    need_initial_flush: false,
                    connection_success_response: None,
                    connection_failure_response: None,
                    initial_remote_data: None,
                    proxy_selector: self.proxy_selector.clone(),
                })
            }
            COMMAND_UDP => {
                if !self.udp_enabled {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "UDP not enabled",
                    ));
                }

                let mut vmess_stream = VmessStream::new(
                    server_stream,
                    true, // is_udp = true
                    data_keys,
                    read_length_shake_reader,
                    write_length_shake_reader,
                    enable_global_padding,
                    Some(prefix_bytes),
                    None,
                );
                if let Some(keys) = length_keys.take() {
                    vmess_stream.set_authenticated_length(keys);
                }

                let unparsed_data = stream_reader.unparsed_data();
                if !unparsed_data.is_empty() {
                    vmess_stream.feed_initial_read_data(unparsed_data)?;
                }

                let server_stream = Box::new(vmess_stream);

                Ok(TcpServerSetupResult::BidirectionalUdp {
                    remote_location,
                    stream: server_stream,
                    need_initial_flush: false,
                    proxy_selector: self.proxy_selector.clone(),
                })
            }
            COMMAND_MUX => {
                if !self.udp_enabled {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "MUX/XUDP requires UDP to be enabled",
                    ));
                }

                // For XUDP mode, use is_udp=false since XUDP wraps the stream
                let mut vmess_stream = VmessStream::new(
                    server_stream,
                    false, // XUDP handles UDP multiplexing, VmessStream sees it as TCP-like
                    data_keys,
                    read_length_shake_reader,
                    write_length_shake_reader,
                    enable_global_padding,
                    Some(prefix_bytes),
                    None,
                );
                if let Some(keys) = length_keys.take() {
                    vmess_stream.set_authenticated_length(keys);
                }

                let unparsed_data = stream_reader.unparsed_data();
                if !unparsed_data.is_empty() {
                    vmess_stream.feed_initial_read_data(unparsed_data)?;
                }

                // Wrap VmessStream with XudpMessageStream for session multiplexing
                let xudp_stream = XudpMessageStream::new(Box::new(vmess_stream))
                    .with_legacy_resolution(!self.proxy_selector.fake_dns_enabled());

                // No unparsed data to feed since VmessStream already consumed it
                // (XUDP framing starts after VMess header)

                Ok(TcpServerSetupResult::SessionBasedUdp {
                    stream: Box::new(xudp_stream),
                    need_initial_flush: false,
                    proxy_selector: self.proxy_selector.clone(),
                })
            }
            unknown_protocol_type => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Unknown requested protocol: {unknown_protocol_type}"),
            )),
        }
    }
}

struct AeadHeaderReader {
    server_stream: Box<dyn AsyncStream>,
    decrypted_header: Vec<u8>,
    cursor: usize,
}

impl AeadHeaderReader {
    fn read_slice_into(&mut self, data: &mut [u8]) -> std::io::Result<()> {
        let len = data.len();
        let chunk = self
            .decrypted_header
            .get(self.cursor..)
            .and_then(|remaining| remaining.get(..len))
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated VMess header")
            })?;
        data.copy_from_slice(chunk);
        self.cursor += len;
        Ok(())
    }

    fn into_stream(self) -> Box<dyn AsyncStream> {
        self.server_stream
    }
}

pub struct VmessTcpClientHandler {
    data_cipher: DataCipher,
    instruction_key: [u8; 16],
    aead_encrypting_key: CipherEncryptingKey,
    udp_enabled: bool,
    /// xray's `AuthenticatedLength` experiment (TCP requests only).
    authenticated_length: bool,
}

impl std::fmt::Debug for VmessTcpClientHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmessTcpClientHandler")
            .field("data_cipher", &self.data_cipher)
            .field("udp_enabled", &self.udp_enabled)
            .finish_non_exhaustive()
    }
}

impl VmessTcpClientHandler {
    /// The security this client puts in its requests (`any` means chacha20-poly1305).
    fn data_cipher_for_request(&self) -> DataCipher {
        match self.data_cipher {
            DataCipher::Aes128Gcm => DataCipher::Aes128Gcm,
            DataCipher::ChaCha20Poly1305 | DataCipher::Any => DataCipher::ChaCha20Poly1305,
            DataCipher::None => DataCipher::None,
        }
    }

    pub fn new(cipher_name: &str, user_id: &str, udp_enabled: bool) -> std::io::Result<Self> {
        let mut user_id_bytes = crate::uuid_util::parse_uuid_any(user_id)?;
        user_id_bytes.extend(b"c48619fe-8f02-49e0-b9e9-edf763e17e21");
        let instruction_key: [u8; 16] = compute_md5(&user_id_bytes);

        let derived_key = super::sha2::kdf(&instruction_key, &[b"AES Auth ID Encryption"]);
        let unbound_key = UnboundCipherKey::new(&AES_128, &derived_key[0..16]).unwrap();
        let aead_encrypting_key = CipherEncryptingKey::ecb(unbound_key).unwrap();

        Ok(Self {
            data_cipher: DataCipher::try_from(cipher_name)?,
            aead_encrypting_key,
            instruction_key,
            udp_enabled,
            authenticated_length: false,
        })
    }

    /// Requests sealed chunk sizes, as an xray client with `"experiments":
    /// "AuthenticatedLength"` does. Only tests use it: shoes' configs have no such option.
    #[cfg(test)]
    pub fn with_authenticated_length(mut self) -> Self {
        self.authenticated_length = true;
        self
    }
}

#[async_trait]
impl TcpClientHandler for VmessTcpClientHandler {
    async fn setup_client_tcp_stream(
        &self,
        mut client_stream: Box<dyn AsyncStream>,
        remote_location: ResolvedLocation,
    ) -> std::io::Result<TcpClientSetupResult> {
        // AEAD allows 120 second delta from the current time.
        // See authid.go in v2ray-core.
        let time_secs = random_auth_id_timestamp()?;

        let mut aead_bytes = [0u8; 16];
        let time_bytes = time_secs.to_be_bytes();
        aead_bytes[0..8].copy_from_slice(&time_bytes);

        rand::rng().fill_bytes(&mut aead_bytes[8..12]);

        let checksum_value = super::crc32::crc32c(&aead_bytes[0..12]);
        let checksum = checksum_value.to_be_bytes();
        aead_bytes[12..16].copy_from_slice(&checksum);

        self.aead_encrypting_key
            .less_safe_encrypt(&mut aead_bytes, EncryptionContext::None)
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "AEAD auth ID encryption failed",
                )
            })?;

        let cert_hash = aead_bytes;

        // max length of encrypted header:
        // 41 (instructions up to addr type) + 256 (max domain name length 255 + 1 length byte) +
        // 15 (max margin length, 4 bits) + 4 (fnv1a hash) = 316 + TAG_LEN
        let mut header_bytes = [0u8; 316 + TAG_LEN];

        header_bytes[0] = 1;

        // this fills:
        // - data encryption iv (16 bytes)
        // - data encryption key (16 bytes)
        // - response authentication v (1 byte)
        rand::rng().fill_bytes(&mut header_bytes[1..34]);

        let data_encryption_iv: &[u8] = &header_bytes[1..17];
        let data_encryption_key: &[u8] = &header_bytes[17..33];
        let response_authentication_v = header_bytes[33];

        // construct everything where we need data_encryption_iv and data_encryption_key now,
        // because instructions_to_addr_type will be encrypted once it's filled.
        // AEAD mode only - use SHA256 for response header keys
        let mut truncated_iv = [0u8; 16];
        let mut truncated_key = [0u8; 16];
        truncated_iv.copy_from_slice(&super::sha2::compute_sha256(data_encryption_iv)[0..16]);
        truncated_key.copy_from_slice(&super::sha2::compute_sha256(data_encryption_key)[0..16]);
        let response_header_iv = truncated_iv;
        let response_header_key = truncated_key;

        let (read_length_shake_reader, write_length_shake_reader) = {
            let mut request_hasher = Shake128::default();
            request_hasher.update(data_encryption_iv);
            let request_reader = request_hasher.finalize_xof();

            let mut response_hasher = Shake128::default();
            response_hasher.update(&response_header_iv);
            let response_reader = response_hasher.finalize_xof();

            (Some(response_reader), Some(request_reader))
        };

        let (encryption_method, unbound_keys) = match self.data_cipher {
            DataCipher::Aes128Gcm => {
                // key is 16 bytes
                (
                    3u8,
                    Some((
                        UnboundKey::new(&AES_128_GCM, &response_header_key).unwrap(),
                        UnboundKey::new(&AES_128_GCM, data_encryption_key).unwrap(),
                    )),
                )
            }
            DataCipher::ChaCha20Poly1305 | DataCipher::Any => {
                // default to chacha.
                // key is 32 bytes
                (
                    4u8,
                    Some((
                        UnboundKey::new(
                            &CHACHA20_POLY1305,
                            &create_chacha_key(&response_header_key),
                        )
                        .unwrap(),
                        UnboundKey::new(
                            &CHACHA20_POLY1305,
                            &create_chacha_key(data_encryption_key),
                        )
                        .unwrap(),
                    )),
                )
            }
            DataCipher::None => (5u8, None),
        };

        let length_keys = if self.authenticated_length {
            Some(authenticated_length_keys(
                self.data_cipher_for_request(),
                data_encryption_key,
                data_encryption_iv,
            )?)
        } else {
            None
        };

        let data_keys = if let Some((unbound_opening_key, unbound_sealing_key)) = unbound_keys {
            let opening_key = OpeningKey::new(
                unbound_opening_key,
                VmessNonceSequence::new(&response_header_iv),
            );
            let sealing_key = SealingKey::new(
                unbound_sealing_key,
                VmessNonceSequence::new(data_encryption_iv),
            );
            Some((opening_key, sealing_key))
        } else {
            None
        };

        // continue filling out other parts of instructions_to_addr_type.

        // set options, standard format data stream and metadata obfuscation
        header_bytes[34] = 0x01 | 0x04 | if length_keys.is_some() { 0x10 } else { 0 };

        // only 4 bits, generate this now before our first await.
        let margin_len: u8 = rand::random::<u8>() & 0xf;
        header_bytes[35] = (margin_len << 4) | encryption_method;

        // specify tcp protocol
        header_bytes[37] = 1;

        let (remote_address, remote_port) = remote_location.into_location().unwrap_components();

        header_bytes[38] = (remote_port >> 8) as u8;
        header_bytes[39] = (remote_port & 0xff) as u8;

        let mut cursor = match remote_address {
            Address::Ipv4(v4addr) => {
                header_bytes[40] = 1;
                header_bytes[41..45].copy_from_slice(&v4addr.octets());
                45
            }
            Address::Ipv6(v6addr) => {
                header_bytes[40] = 3;
                header_bytes[41..57].copy_from_slice(&v6addr.octets());
                57
            }
            Address::Hostname(hostname) => {
                if hostname.len() > 255 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Hostname is too long: {hostname}"),
                    ));
                }
                header_bytes[40] = 2;
                header_bytes[41] = hostname.len() as u8;
                header_bytes[42..42 + hostname.len()].copy_from_slice(hostname.as_bytes());
                42 + hostname.len()
            }
        };

        if margin_len > 0 {
            rand::rng().fill_bytes(&mut header_bytes[cursor..cursor + margin_len as usize]);
            cursor += margin_len as usize;
        }

        let mut fnv_hasher = Fnv1aHasher::new();
        fnv_hasher.write(&header_bytes[0..cursor]);
        let check_bytes = fnv_hasher.finish().to_be_bytes();
        header_bytes[cursor..cursor + 4].copy_from_slice(&check_bytes);
        cursor += 4;

        // AEAD mode only
        let mut encrypted_payload_length = [0u8; 18];
        let mut nonce = [0u8; 8];
        rand::rng().fill_bytes(&mut nonce);

        let header_length_aead_key = super::sha2::kdf(
            &self.instruction_key,
            &[b"VMess Header AEAD Key_Length", &cert_hash, &nonce],
        );

        let header_length_nonce = super::sha2::kdf(
            &self.instruction_key,
            &[b"VMess Header AEAD Nonce_Length", &cert_hash, &nonce],
        );

        let unbound_key = UnboundKey::new(&AES_128_GCM, &header_length_aead_key[0..16]).unwrap();

        let mut sealing_key = SealingKey::new(
            unbound_key,
            SingleUseNonce::new(&header_length_nonce[0..12]),
        );

        encrypted_payload_length[0] = (cursor >> 8) as u8;
        encrypted_payload_length[1] = (cursor & 0xff) as u8;

        let tag = sealing_key
            .seal_in_place_separate_tag(Aad::from(&cert_hash), &mut encrypted_payload_length[0..2])
            .unwrap();

        encrypted_payload_length[2..].copy_from_slice(tag.as_ref());

        let header_aead_key = super::sha2::kdf(
            &self.instruction_key,
            &[b"VMess Header AEAD Key", &cert_hash, &nonce],
        );

        let header_nonce = super::sha2::kdf(
            &self.instruction_key,
            &[b"VMess Header AEAD Nonce", &cert_hash, &nonce],
        );

        // TODO: don't unwrap
        let unbound_key = UnboundKey::new(&AES_128_GCM, &header_aead_key[0..16]).unwrap();
        let mut sealing_key =
            SealingKey::new(unbound_key, SingleUseNonce::new(&header_nonce[0..12]));
        let tag = sealing_key
            .seal_in_place_separate_tag(Aad::from(&cert_hash), &mut header_bytes[0..cursor])
            .unwrap();

        header_bytes[cursor..cursor + TAG_LEN].copy_from_slice(tag.as_ref());
        cursor += TAG_LEN;

        // Build complete AEAD request in a single buffer to avoid multiple writes as some
        // servers expect to read the entire header in one shot
        let total_len = 16 + 18 + 8 + cursor;
        let mut complete_request = Vec::with_capacity(total_len);
        complete_request.extend_from_slice(&cert_hash);
        complete_request.extend_from_slice(&encrypted_payload_length);
        complete_request.extend_from_slice(&nonce);
        complete_request.extend_from_slice(&header_bytes[0..cursor]);

        write_all(&mut client_stream, &complete_request).await?;

        // Flush the entire request.
        client_stream.flush().await?;

        // Info for reading the server response, which arrives along with the initial data.
        // Always AEAD mode
        let read_header_info = ReadHeaderInfo {
            response_header_key,
            response_header_iv,
            response_authentication_v,
        };

        let mut client_stream = Box::new(VmessStream::new(
            client_stream,
            false,
            data_keys,
            read_length_shake_reader,
            write_length_shake_reader,
            false,
            None,
            Some(read_header_info),
        ));
        if let Some(keys) = length_keys {
            client_stream.set_authenticated_length(keys);
        }

        Ok(TcpClientSetupResult {
            client_stream,
            early_data: None,
        })
    }

    fn supports_udp_over_tcp(&self) -> bool {
        self.udp_enabled // VMess supports UDP-over-TCP tunneling when enabled
    }

    async fn setup_client_udp_bidirectional(
        &self,
        client_stream: Box<dyn AsyncStream>,
        target: ResolvedLocation,
    ) -> std::io::Result<Box<dyn AsyncMessageStream>> {
        // VMess single-target UDP mode: Send VMess header with COMMAND_UDP (2)
        // and destination address. Uses VmessStream with is_udp=true.
        self.setup_udp_stream_impl(client_stream, target.into_location())
            .await
    }
}

impl VmessTcpClientHandler {
    /// Setup UDP stream for VMess single-target bidirectional UDP mode.
    /// Sends VMess header with COMMAND_UDP (2) and the destination address.
    async fn setup_udp_stream_impl(
        &self,
        mut client_stream: Box<dyn AsyncStream>,
        remote_location: NetLocation,
    ) -> std::io::Result<Box<dyn AsyncMessageStream>> {
        // VMess single-target UDP mode: Send VMess header with COMMAND_UDP (2).
        // Same as TCP setup but with command=2 and is_udp=true for VmessStream.

        // AEAD allows 120 second delta from the current time.
        let time_secs = random_auth_id_timestamp()?;

        let mut aead_bytes = [0u8; 16];
        let time_bytes = time_secs.to_be_bytes();
        aead_bytes[0..8].copy_from_slice(&time_bytes);

        rand::rng().fill_bytes(&mut aead_bytes[8..12]);

        let checksum_value = super::crc32::crc32c(&aead_bytes[0..12]);
        let checksum = checksum_value.to_be_bytes();
        aead_bytes[12..16].copy_from_slice(&checksum);

        self.aead_encrypting_key
            .less_safe_encrypt(&mut aead_bytes, EncryptionContext::None)
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "AEAD auth ID encryption failed",
                )
            })?;

        let cert_hash = aead_bytes;

        // max length of encrypted header (same as TCP):
        // 41 (instructions up to addr type) + 256 (max domain name length) +
        // 15 (max margin length) + 4 (fnv1a hash) = 316 + TAG_LEN
        let mut header_bytes = [0u8; 316 + TAG_LEN];

        header_bytes[0] = 1; // version

        // Fill encryption keys and response auth:
        // - data encryption iv (16 bytes)
        // - data encryption key (16 bytes)
        // - response authentication v (1 byte)
        rand::rng().fill_bytes(&mut header_bytes[1..34]);

        let data_encryption_iv: &[u8] = &header_bytes[1..17];
        let data_encryption_key: &[u8] = &header_bytes[17..33];
        let response_authentication_v = header_bytes[33];

        // AEAD mode only - use SHA256 for response header keys
        let mut truncated_iv = [0u8; 16];
        let mut truncated_key = [0u8; 16];
        truncated_iv.copy_from_slice(&super::sha2::compute_sha256(data_encryption_iv)[0..16]);
        truncated_key.copy_from_slice(&super::sha2::compute_sha256(data_encryption_key)[0..16]);
        let response_header_iv = truncated_iv;
        let response_header_key = truncated_key;

        let (read_length_shake_reader, write_length_shake_reader) = {
            let mut request_hasher = Shake128::default();
            request_hasher.update(data_encryption_iv);
            let request_reader = request_hasher.finalize_xof();

            let mut response_hasher = Shake128::default();
            response_hasher.update(&response_header_iv);
            let response_reader = response_hasher.finalize_xof();

            (Some(response_reader), Some(request_reader))
        };

        let (encryption_method, unbound_keys) = match self.data_cipher {
            DataCipher::Aes128Gcm => (
                3u8,
                Some((
                    UnboundKey::new(&AES_128_GCM, &response_header_key).unwrap(),
                    UnboundKey::new(&AES_128_GCM, data_encryption_key).unwrap(),
                )),
            ),
            DataCipher::ChaCha20Poly1305 | DataCipher::Any => (
                4u8,
                Some((
                    UnboundKey::new(&CHACHA20_POLY1305, &create_chacha_key(&response_header_key))
                        .unwrap(),
                    UnboundKey::new(&CHACHA20_POLY1305, &create_chacha_key(data_encryption_key))
                        .unwrap(),
                )),
            ),
            DataCipher::None => (5u8, None),
        };

        let data_keys = if let Some((unbound_opening_key, unbound_sealing_key)) = unbound_keys {
            let opening_key = OpeningKey::new(
                unbound_opening_key,
                VmessNonceSequence::new(&response_header_iv),
            );
            let sealing_key = SealingKey::new(
                unbound_sealing_key,
                VmessNonceSequence::new(data_encryption_iv),
            );
            Some((opening_key, sealing_key))
        } else {
            None
        };

        // Set options: standard format data stream and metadata obfuscation
        header_bytes[34] = 0x01 | 0x04;

        // Margin length (4 bits) + encryption method
        let margin_len: u8 = rand::random::<u8>() & 0xf;
        header_bytes[35] = (margin_len << 4) | encryption_method;

        // Reserved byte
        header_bytes[36] = 0;

        // Command = UDP (2) instead of TCP (1)
        header_bytes[37] = COMMAND_UDP;

        let (remote_address, remote_port) = remote_location.unwrap_components();

        header_bytes[38] = (remote_port >> 8) as u8;
        header_bytes[39] = (remote_port & 0xff) as u8;

        let mut cursor = match remote_address {
            Address::Ipv4(v4addr) => {
                header_bytes[40] = 1;
                header_bytes[41..45].copy_from_slice(&v4addr.octets());
                45
            }
            Address::Ipv6(v6addr) => {
                header_bytes[40] = 3;
                header_bytes[41..57].copy_from_slice(&v6addr.octets());
                57
            }
            Address::Hostname(hostname) => {
                if hostname.len() > 255 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Hostname is too long: {hostname}"),
                    ));
                }
                header_bytes[40] = 2;
                header_bytes[41] = hostname.len() as u8;
                header_bytes[42..42 + hostname.len()].copy_from_slice(hostname.as_bytes());
                42 + hostname.len()
            }
        };

        if margin_len > 0 {
            rand::rng().fill_bytes(&mut header_bytes[cursor..cursor + margin_len as usize]);
            cursor += margin_len as usize;
        }

        let mut fnv_hasher = Fnv1aHasher::new();
        fnv_hasher.write(&header_bytes[0..cursor]);
        let check_bytes = fnv_hasher.finish().to_be_bytes();
        header_bytes[cursor..cursor + 4].copy_from_slice(&check_bytes);
        cursor += 4;

        // AEAD encryption of header
        let mut encrypted_payload_length = [0u8; 18];
        let mut nonce = [0u8; 8];
        rand::rng().fill_bytes(&mut nonce);

        let header_length_aead_key = super::sha2::kdf(
            &self.instruction_key,
            &[b"VMess Header AEAD Key_Length", &cert_hash, &nonce],
        );

        let header_length_nonce = super::sha2::kdf(
            &self.instruction_key,
            &[b"VMess Header AEAD Nonce_Length", &cert_hash, &nonce],
        );

        let unbound_key = UnboundKey::new(&AES_128_GCM, &header_length_aead_key[0..16]).unwrap();

        let mut sealing_key = SealingKey::new(
            unbound_key,
            SingleUseNonce::new(&header_length_nonce[0..12]),
        );

        encrypted_payload_length[0] = (cursor >> 8) as u8;
        encrypted_payload_length[1] = (cursor & 0xff) as u8;

        let tag = sealing_key
            .seal_in_place_separate_tag(Aad::from(&cert_hash), &mut encrypted_payload_length[0..2])
            .unwrap();

        encrypted_payload_length[2..].copy_from_slice(tag.as_ref());

        let header_aead_key = super::sha2::kdf(
            &self.instruction_key,
            &[b"VMess Header AEAD Key", &cert_hash, &nonce],
        );

        let header_nonce = super::sha2::kdf(
            &self.instruction_key,
            &[b"VMess Header AEAD Nonce", &cert_hash, &nonce],
        );

        let unbound_key = UnboundKey::new(&AES_128_GCM, &header_aead_key[0..16]).unwrap();
        let mut sealing_key =
            SealingKey::new(unbound_key, SingleUseNonce::new(&header_nonce[0..12]));
        let tag = sealing_key
            .seal_in_place_separate_tag(Aad::from(&cert_hash), &mut header_bytes[0..cursor])
            .unwrap();

        header_bytes[cursor..cursor + TAG_LEN].copy_from_slice(tag.as_ref());
        cursor += TAG_LEN;

        // Build complete AEAD request in a single buffer
        let total_len = 16 + 18 + 8 + cursor;
        let mut complete_request = Vec::with_capacity(total_len);
        complete_request.extend_from_slice(&cert_hash);
        complete_request.extend_from_slice(&encrypted_payload_length);
        complete_request.extend_from_slice(&nonce);
        complete_request.extend_from_slice(&header_bytes[0..cursor]);

        write_all(&mut client_stream, &complete_request).await?;
        client_stream.flush().await?;

        // Info for reading the server response
        let read_header_info = ReadHeaderInfo {
            response_header_key,
            response_header_iv,
            response_authentication_v,
        };

        // Create VmessStream with is_udp=true for bidirectional UDP
        let vmess_stream = VmessStream::new(
            client_stream,
            true, // is_udp = true for bidirectional UDP mode
            data_keys,
            read_length_shake_reader,
            write_length_shake_reader,
            false,
            None,
            Some(read_header_info),
        );

        Ok(Box::new(vmess_stream))
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;

    #[tokio::test]
    async fn corrected_clock_drives_generation_and_preserves_replay_high_water() {
        const CHILD: &str = "SHOES_VMESS_CLOCK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            shoes_test_support::isolated::run_isolated(
                "vmess::vmess_handler::header_tests::corrected_clock_drives_generation_and_preserves_replay_high_water",
                CHILD,
                "1",
            );
            return;
        }
        use tokio::io::AsyncReadExt;
        let uuid = crate::uuid_util::generate_uuid();
        let client = VmessTcpClientHandler::new("none", &uuid, true).unwrap();
        let server = VmessTcpServerHandler::new(
            "none",
            &uuid,
            true,
            Arc::new(ClientProxySelector::new(vec![])),
            Arc::new(crate::resolver::NativeResolver::new()),
        )
        .unwrap();
        let raw = unix_time_secs(SystemTime::now()).unwrap();
        let _first = crate::clock::test_offset(600_000_000);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            for udp in [false, true] {
                let (transport, mut wire) = tokio::io::duplex(4096);
                let target =
                    ResolvedLocation::new(NetLocation::from_str("127.0.0.1:443", None).unwrap());
                let before = unix_time_secs(SystemTime::now()).unwrap();
                if udp {
                    client
                        .setup_client_udp_bidirectional(Box::new(transport), target)
                        .await
                        .unwrap();
                } else {
                    client
                        .setup_client_tcp_stream(Box::new(transport), target)
                        .await
                        .unwrap();
                }
                let mut auth_id = [0; 16];
                wire.read_exact(&mut auth_id).await.unwrap();
                let after = unix_time_secs(SystemTime::now()).unwrap();
                let VmessAuth::Single {
                    aead_decrypting_key,
                    ..
                } = &server.auth
                else {
                    unreachable!()
                };
                aead_decrypting_key
                    .decrypt(&mut auth_id, DecryptionContext::None)
                    .unwrap();
                assert_eq!(
                    super::super::crc32::crc32c(&auth_id[..12]),
                    u32::from_be_bytes(auth_id[12..].try_into().unwrap())
                );
                let generated = u64::from_be_bytes(auth_id[..8].try_into().unwrap());
                let earliest = before + 600 - AUTH_ID_TIME_WINDOW_SECS;
                let latest = after + 600 + AUTH_ID_TIME_WINDOW_SECS;
                assert!(
                    (earliest..=latest).contains(&generated),
                    "UDP {udp}: timestamp {generated}, expected {earliest}..={latest}"
                );
            }
        })
        .await
        .expect("VMess setup did not produce an AuthID");
        let identity = rand::random();
        let auth_id = rand::random();
        super::super::replay::admit(identity, auth_id, raw + 600).unwrap();
        assert!(super::super::replay::admit(identity, auth_id, raw + 600).is_err());
        let _forward = crate::clock::test_offset(1_200_000_000);
        assert!(super::super::replay::admit(identity, rand::random(), 0).is_err());
        let _backward = crate::clock::test_offset(600_000_000);
        // A clock correction must preserve the old ID and allow a fresh one.
        let error = super::super::replay::admit(identity, auth_id, raw + 600).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("VMess replay"));
        let fresh = rand::random();
        super::super::replay::admit(identity, fresh, raw + 600).unwrap();
        assert!(super::super::replay::admit(identity, fresh, raw + 600).is_err());
        let _recovered = crate::clock::test_offset(1_200_000_000);
        let timestamp = crate::clock::unix_seconds().unwrap();
        let auth_id = rand::random();
        super::super::replay::admit(identity, auth_id, timestamp).unwrap();
        assert!(super::super::replay::admit(identity, auth_id, timestamp).is_err());
    }

    #[test]
    fn configured_ciphers_share_one_fallible_parser() {
        for (name, cipher) in [
            ("", DataCipher::Any),
            ("any", DataCipher::Any),
            ("none", DataCipher::None),
            ("aes-128-gcm", DataCipher::Aes128Gcm),
            ("chacha20-poly1305", DataCipher::ChaCha20Poly1305),
            ("chacha20-ietf-poly1305", DataCipher::ChaCha20Poly1305),
        ] {
            assert_eq!(DataCipher::try_from(name).unwrap(), cipher);
        }
        let uuid = crate::uuid_util::generate_uuid();
        for name in ["auto", "AES-128-GCM", "unsupported"] {
            let expected = format!("unsupported VMess cipher: {name}");
            let server = VmessTcpServerHandler::new(
                name,
                &uuid,
                false,
                Arc::new(ClientProxySelector::new(vec![])),
                Arc::new(crate::resolver::NativeResolver::new()),
            );
            let client = VmessTcpClientHandler::new(name, &uuid, false);
            for error in [
                DataCipher::try_from(name).unwrap_err(),
                server.unwrap_err(),
                client.unwrap_err(),
            ] {
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
                assert_eq!(error.to_string(), expected);
            }
        }
    }

    #[tokio::test]
    async fn replay_protection_survives_handler_recreation() {
        let uuid = crate::uuid_util::generate_uuid();
        let client = VmessTcpClientHandler::new("none", &uuid, false).unwrap();
        let make_auth_id = |valid_checksum: bool, timestamp: u64| {
            let mut id = [0; 16];
            id[..8].copy_from_slice(&timestamp.to_be_bytes());
            let checksum = super::super::crc32::crc32c(&id[..12]) ^ u32::from(!valid_checksum);
            id[12..].copy_from_slice(&checksum.to_be_bytes());
            client
                .aead_encrypting_key
                .less_safe_encrypt(&mut id, EncryptionContext::None)
                .unwrap();
            id
        };
        let now = unix_time_secs(SystemTime::now()).unwrap();
        for (id, expected) in [
            (make_auth_id(false, now), std::io::ErrorKind::InvalidData),
            (
                make_auth_id(true, now.saturating_sub(121)),
                std::io::ErrorKind::InvalidData,
            ),
            (
                make_auth_id(true, now),
                std::io::ErrorKind::ConnectionAborted,
            ),
            (
                make_auth_id(true, now),
                std::io::ErrorKind::PermissionDenied,
            ),
        ] {
            let handler = VmessTcpServerHandler::new(
                "none",
                &uuid,
                false,
                Arc::new(ClientProxySelector::new(vec![])),
                Arc::new(crate::resolver::NativeResolver::new()),
            )
            .unwrap();
            let (server, mut peer) = tokio::io::duplex(64);
            peer.write_all(&id).await.unwrap();
            drop(peer);
            let error = match handler.setup_server_stream(Box::new(server)).await {
                Err(error) => error,
                Ok(_) => panic!("header unexpectedly accepted"),
            };
            assert_eq!(error.kind(), expected, "{error}");
        }
    }

    #[tokio::test]
    async fn decrypted_header_reads_are_bounded_and_non_consuming_on_error() {
        for len in [0, 1, 16, 37, 38] {
            let (stream, _) = tokio::io::duplex(1);
            let mut reader = AeadHeaderReader {
                server_stream: Box::new(stream),
                decrypted_header: vec![7; len],
                cursor: 0,
            };
            assert_eq!(reader.read_slice_into(&mut [0; 38]).is_ok(), len == 38);
            if len < 38 {
                assert_eq!(reader.cursor, 0);
                reader.read_slice_into(&mut vec![0; len]).unwrap();
            }
            reader.read_slice_into(&mut []).unwrap();
            assert_eq!(
                reader.read_slice_into(&mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[test]
    fn clock_before_epoch_is_an_error() {
        assert!(
            unix_time_secs(SystemTime::UNIX_EPOCH - std::time::Duration::from_secs(1)).is_err()
        );
        assert_eq!(unix_time_secs(SystemTime::UNIX_EPOCH).unwrap(), 0);
    }
}
