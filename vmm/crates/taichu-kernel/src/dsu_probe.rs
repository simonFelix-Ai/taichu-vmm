// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
//! Read-only DSU inventory for the RAM qualification image.

use core::arch::global_asm;
use taichu_arch::context::{ExceptionSource, TrapFrame};
use taichu_arch::sysreg::ExceptionClass;

global_asm!(
    r#"
    .pushsection .text
    .macro dsu_read name, register
    .global \name
    .type \name, %function
\name:
    mrs x0, \register
    ret
    .size \name, .-\name
    .endm
    dsu_read qual_dsu_id, S3_0_C15_C3_1
    dsu_read qual_dsu_partition, S3_0_C15_C4_3
    dsu_read qual_dsu_scheme, S3_0_C15_C4_0
    .popsection
"#
);

extern "C" {
    fn qual_dsu_id() -> u64;
    fn qual_dsu_partition() -> u64;
    fn qual_dsu_scheme() -> u64;
}

pub fn report(cpu: usize) {
    // SAFETY: Reads run with the EL2 vectors installed. A local undefined or
    // trapped instruction at one of these three PCs returns an explicit sentinel.
    let (id, partition, scheme) =
        unsafe { (qual_dsu_id(), qual_dsu_partition(), qual_dsu_scheme()) };
    crate::kprintln!(
        "[RKQUAL-DSU] cpu={cpu} id={id:#x} partition={partition:#x} scheme={scheme:#x}"
    );
}

pub fn recover_read(frame: &mut TrapFrame, source: ExceptionSource) -> bool {
    if source != ExceptionSource::CurrentElSpxSync
        || !matches!(
            frame.esr().ec(),
            ExceptionClass::Unknown | ExceptionClass::SysReg
        )
        || ![qual_dsu_id, qual_dsu_partition, qual_dsu_scheme]
            .iter()
            .any(|read| *read as usize as u64 == frame.elr_el2)
    {
        return false;
    }
    frame.x[0] = u64::MAX;
    frame.elr_el2 += 4;
    true
}
