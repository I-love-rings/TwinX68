//! X68000 の起動セクタ感染型ウイルスの検出と、SRAM の修復。
//!
//! 配布されているフロッピーイメージには、このウイルスに感染したものが混じっている。
//! 感染したディスクから起動すると、ウイルスは起動セクタ 1024 バイト（Human68k 1.00 の起動処理＋本体）を SRAM の $ED3C00 に写し、
//! SRAM の起動番地（$ED0010）を $ED3F60、起動装置（$ED0018）を $B000（SRAM から起動）に書き換える。以後は電源を入れるたびに
//! SRAM の本体が先に動き、ドライブ 0・1 のディスクの起動セクタを読んで、標準の「Hudson soft」のものなら自分を書き込む。
//! ドライブ 1 のディスクが標準の起動セクタでないと、読み直しを永久に繰り返すので、起動しなくなる。
//!
//! 印は、SRAM に置かれる本体の先頭の命令列
//! （lea $2000.l,a1 / move.w #$9070,d1 / move.l #$3000001,d2 / move.l #$400,d3）。起動セクタにも SRAM にも同じものがある。

use crate::disk::Disk;

pub const SIG: [u8; 22] = [
    0x43, 0xF9, 0x00, 0x00, 0x20, 0x00, 0x32, 0x3C, 0x90, 0x70, 0x24, 0x3C, 0x03, 0x00, 0x00, 0x01, 0x26, 0x3C, 0x00, 0x00, 0x04, 0x00,
];

fn find(data: &[u8]) -> bool {
    data.windows(SIG.len()).any(|w| w == SIG)
}

/// ディスクの起動セクタ（トラック 0・ヘッド 0）にウイルスがいるか
pub fn disk_infected(disk: &Disk) -> bool {
    disk.track(0, 0).map(|t| t.sectors.iter().any(|s| find(&s.data))).unwrap_or(false)
}

/// SRAM にウイルスがいるか。ウイルスが使うのは標準の 16KB だけなので、増設した分（SRAM ディスクのファイル）は見ない。
pub fn sram_infected(sram: &[u8]) -> bool {
    find(&sram[..sram.len().min(0x4000)])
}

/// SRAM からウイルスを取り除く。起動番地と起動装置を標準に戻し、本体の置かれる $3C00〜$3FFF と、目印の 2 バイトを消す。
/// ほかの設定には触らない。取り除いたら true。
pub fn clean_sram(sram: &mut [u8]) -> bool {
    if sram.len() < 0x4000 || !sram_infected(sram) {
        return false;
    }
    if sram[0x10..0x14] == [0x00, 0xED, 0x3F, 0x60] {
        sram[0x10..0x14].copy_from_slice(&[0x00, 0xED, 0x01, 0x00]);
    }
    if sram[0x18..0x1A] == [0xB0, 0x00] {
        sram[0x18..0x1A].copy_from_slice(&[0, 0]);
    }
    if sram[0x415..0x417] == [0xF7, 0xF0] {
        sram[0x415..0x417].copy_from_slice(&[0, 0]);
    }
    sram[0x3C00..0x4000].fill(0);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_sram() {
        let mut s = vec![0u8; 0x4000];
        assert!(!clean_sram(&mut s));
        s[0x10..0x14].copy_from_slice(&[0x00, 0xED, 0x3F, 0x60]);
        s[0x18] = 0xB0;
        s[0x415] = 0xF7;
        s[0x416] = 0xF0;
        s[0x3F64..0x3F64 + SIG.len()].copy_from_slice(&SIG);
        s[0x70] = 0x0F; // ほかの設定
        assert!(sram_infected(&s));
        assert!(clean_sram(&mut s));
        assert!(!sram_infected(&s));
        assert_eq!(s[0x10..0x14], [0x00, 0xED, 0x01, 0x00]);
        assert_eq!(s[0x18..0x1A], [0, 0]);
        assert_eq!(s[0x415..0x417], [0, 0]);
        assert_eq!(s[0x70], 0x0F);
    }
}
