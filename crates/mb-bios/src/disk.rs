//! The boot disk through INT 13h extensions (512-byte sectors).
use mb_blockdev::{BlockDevice, Error, Result, check_request};

use crate::bios::{self, Regs};

const BOUNCE: usize = 0x70000;
const DAP: usize = 0x4080;
/// Sectors per BIOS call (32 KiB: within every BIOS's limits).
const CHUNK: u64 = 64;

#[derive(Debug, Clone)]
pub struct BiosDisk {
    pub drive: u8,
    sectors: u64,
    block_size: u32,
}

impl BiosDisk {
    pub fn open(drive: u8) -> core::result::Result<Self, &'static str> {
        let mut r = Regs {
            eax: 0x4100,
            ebx: 0x55aa,
            edx: u32::from(drive),
            ..Regs::default()
        };
        bios::int(0x13, &mut r);
        if r.carry() || r.ebx & 0xffff != 0xaa55 || r.ecx & 1 == 0 {
            return Err("the BIOS has no INT 13h extensions for the boot disk");
        }
        const PARAMS: usize = 0x4000;
        bios::poke::<u16>(PARAMS, 0x1e);
        let mut r = Regs {
            eax: 0x4800,
            edx: u32::from(drive),
            esi: PARAMS as u32,
            ..Regs::default()
        };
        bios::int(0x13, &mut r);
        if r.carry() {
            return Err("INT 13h AH=48h failed");
        }
        let sectors: u64 = bios::peek(PARAMS + 16);
        let block_size = u32::from(bios::peek::<u16>(PARAMS + 24));
        if block_size != 512 {
            return Err("only 512-byte sectors are supported in BIOS mode");
        }
        Ok(BiosDisk {
            drive,
            sectors,
            block_size,
        })
    }

    fn xfer(&self, write: bool, lba: u64, count: u64) -> Result<()> {
        bios::poke::<u8>(DAP, 0x10);
        bios::poke::<u8>(DAP + 1, 0);
        bios::poke::<u16>(DAP + 2, count as u16);
        bios::poke::<u16>(DAP + 4, 0);
        bios::poke::<u16>(DAP + 6, (BOUNCE >> 4) as u16);
        bios::poke::<u64>(DAP + 8, lba);
        let mut r = Regs {
            eax: if write { 0x4300 } else { 0x4200 },
            edx: u32::from(self.drive),
            esi: DAP as u32,
            ..Regs::default()
        };
        bios::int(0x13, &mut r);
        if r.carry() {
            log::debug!(
                "INT 13h AH={:02x}h LBA {lba} x{count}: error {:02x}h",
                if write { 0x43 } else { 0x42 },
                r.ah()
            );
            return Err(Error::Io(i64::from(r.ah())));
        }
        Ok(())
    }
}

impl BlockDevice for BiosDisk {
    fn block_size(&self) -> u32 {
        self.block_size
    }
    fn num_blocks(&self) -> u64 {
        self.sectors
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        check_request(self, lba, buf.len())?;
        let bs = u64::from(self.block_size);
        for (i, chunk) in buf.chunks_mut((CHUNK * bs) as usize).enumerate() {
            let n = chunk.len() as u64 / bs;
            self.xfer(false, lba + i as u64 * CHUNK, n)?;
            bios::copy_from_low(BOUNCE, chunk);
        }
        Ok(())
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
        check_request(self, lba, buf.len())?;
        let bs = u64::from(self.block_size);
        for (i, chunk) in buf.chunks((CHUNK * bs) as usize).enumerate() {
            let n = chunk.len() as u64 / bs;
            bios::copy_to_low(BOUNCE, chunk);
            self.xfer(true, lba + i as u64 * CHUNK, n)?;
        }
        Ok(())
    }
}
