use aes::cipher::{BlockEncryptMut, KeyIvInit};
use aes::Aes128;
use cbc::cipher::block_padding::Pkcs7;
use cbc::Encryptor;

type Aes128CbcEnc = Encryptor<Aes128>;

pub fn encrypt_aes_128_cbc(key: &[u8; 16], iv: &[u8; 16], plaintext: &str) -> Vec<u8> {
    let cipher = Aes128CbcEnc::new(key.into(), iv.into());
    let pt_bytes = plaintext.as_bytes();
    let pad_len = 16 - (pt_bytes.len() % 16);
    let mut buffer = vec![0u8; pt_bytes.len() + pad_len];
    buffer[..pt_bytes.len()].copy_from_slice(pt_bytes);
    cipher
        .encrypt_padded_mut::<Pkcs7>(&mut buffer, pt_bytes.len())
        .expect("encrypting into correctly sized buffer")
        .to_vec()
}
