//! The signs of a cell-site simulator in the broadcast of an LTE cell: the checks of Rayhunter's broadcast analyzers over
//! the system information that the stack reads. An SIB1 that schedules fewer than two system information blocks
//! (`incomplete_sib`), a UMTS or GSM carrier of SIB6 or SIB7 with a higher reselection priority than the LTE carriers
//! (`sib7_downgrade`), and a network, area or cell identity that changes after the first read (`identity_changed`).
//!
//! The signs are advice: nothing is dropped. The check of Rayhunter from the connection layer (an identity request that
//! follows a connection without authentication) needs the messages to a phone, which this stack never decodes.
//!
//! Rayhunter: <https://efforg.github.io/rayhunter/heuristics.html>.

use super::{IdentityOut, LteCell, OtherSystem};
use crate::decoder::plural;

sdrkit_core::flag_set! {
    /// The signs of a cell-site simulator in what an LTE cell broadcasts.
    pub struct CellSigns {
        INCOMPLETE_SIB = (
            "incomplete_sib",
            "Incomplete SIB",
            "SIB1 schedules fewer than two system information messages."
        ),
        SIB7_DOWNGRADE = (
            "sib7_downgrade",
            "SIB6/7 downgrade",
            "SIB6 or SIB7 advertises a UMTS or GSM carrier with a higher reselection priority than the LTE carriers."
        ),
        IDENTITY_CHANGED = (
            "identity_changed",
            "Identity changed",
            "The network, area or cell identity of the cell changed after it was first read."
        ),
    }
}

/// One sign of a cell and what the cell shows of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sign {
    /// The flag of the sign.
    pub flag: CellSigns,
    /// What the cell shows, for people.
    pub text: String,
}

/// The identity that SIB1 of `c` reads: the primary network, the tracking area and the cell identity.
pub fn identity(c: &LteCell) -> Option<IdentityOut> {
    let s = c.sib1.as_ref()?;
    Some(IdentityOut {
        plmn: s.plmns.first().cloned().unwrap_or_default(),
        tac: s.tac,
        cell_id: s.cell_id,
    })
}

/// The highest LTE reselection priority of `c`: of the serving carrier of SIB3 and of the inter-frequency carriers of SIB5.
fn lte_priority(c: &LteCell) -> Option<u8> {
    c.sib3
        .iter()
        .map(|s| s.priority)
        .chain(c.sib5_inter_frequencies.iter().flatten().filter_map(|f| f.priority))
        .max()
}

/// The highest reselection priority among the UMTS carriers of SIB6 and the GSM carriers of SIB7, with its system.
/// The carriers of CDMA2000 (SIB8) and NR (SIB24) do not count.
fn legacy_priority(c: &LteCell) -> Option<(&'static str, u8)> {
    c.other_carriers
        .iter()
        .filter_map(|o| {
            let system = match o.system {
                OtherSystem::Gsm => "GSM",
                OtherSystem::UmtsFdd | OtherSystem::UmtsTdd => "UMTS",
                OtherSystem::Cdma2000Hrpd | OtherSystem::Cdma2000OneX | OtherSystem::Nr => return None,
            };
            o.priority.map(|p| (system, p))
        })
        .max_by_key(|&(_, p)| p)
}

/// Whether SIB1 schedules fewer than two system information blocks, with the number it schedules.
fn incomplete(c: &LteCell) -> Option<usize> {
    let s = c.sib1.as_ref()?;
    let n = s.scheduling.len();
    (n < 2).then_some(n)
}

/// The legacy system, its priority and the highest LTE priority when a legacy carrier outranks the LTE carriers.
fn downgrade(c: &LteCell) -> Option<(&'static str, u8, Option<u8>)> {
    let (system, p) = legacy_priority(c)?;
    let lte = lte_priority(c);
    // Without a priority of an LTE carrier read yet (SIB3, SIB5), a legacy priority of 0 is what a network that only
    // lists GSM carriers leaves them at: no sign until a priority above 0 shows, or an LTE priority is read.
    lte.map_or(p > 0, |l| p > l).then_some((system, p, lte))
}

/// Whether the identity that SIB1 reads differs from the first identity read, without the texts.
fn identity_changed(c: &LteCell) -> bool {
    let (Some(s), Some(first)) = (&c.sib1, &c.identity_first) else {
        return false;
    };
    let plmn = s.plmns.first().map(String::as_str).unwrap_or_default();
    plmn != first.plmn || s.tac != first.tac || s.cell_id != first.cell_id
}

/// The flags of the signs in the broadcast of `c`, without the texts.
pub fn mask(c: &LteCell) -> CellSigns {
    let mut flags = CellSigns::empty();
    if incomplete(c).is_some() {
        flags.insert(CellSigns::INCOMPLETE_SIB);
    }
    if downgrade(c).is_some() {
        flags.insert(CellSigns::SIB7_DOWNGRADE);
    }
    if identity_changed(c) {
        flags.insert(CellSigns::IDENTITY_CHANGED);
    }
    flags
}

/// The signs in the broadcast of `c`, in the order of [`CellSigns::FLAGS`].
pub fn signs(c: &LteCell) -> Vec<Sign> {
    let mut out = Vec::new();
    if let Some(n) = incomplete(c) {
        let text = if n == 0 {
            "SIB1 schedules no system information message".to_owned()
        } else {
            format!("SIB1 schedules {n} system information message{}", plural(n))
        };
        out.push(Sign {
            flag: CellSigns::INCOMPLETE_SIB,
            text,
        });
    }
    if let Some((system, p, lte)) = downgrade(c) {
        let text = match lte {
            Some(l) => format!("{system} at reselection priority {p} over LTE at priority {l}"),
            None => format!("{system} at reselection priority {p} and no LTE priority"),
        };
        out.push(Sign {
            flag: CellSigns::SIB7_DOWNGRADE,
            text,
        });
    }
    if identity_changed(c) {
        if let (Some(now), Some(first)) = (identity(c), &c.identity_first) {
            out.push(Sign {
                flag: CellSigns::IDENTITY_CHANGED,
                text: format!(
                    "identity {} TAC {} cell {} changed from {} TAC {} cell {}",
                    now.plmn, now.tac, now.cell_id, first.plmn, first.tac, first.cell_id
                ),
            });
        }
    }
    out
}

/// The flags of `signs`.
pub fn flags(signs: &[Sign]) -> CellSigns {
    signs.iter().fold(CellSigns::empty(), |f, s| f | s.flag)
}

/// The text of `signs` for people: the sentences joined with "; ". Empty for no sign.
pub fn text(signs: &[Sign]) -> String {
    signs
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lte::{InterOut, OtherCarrier, SchedOut, Sib1Out, Sib3Out};

    fn sib1(scheduling: usize, tac: u16, cell_id: u32) -> Sib1Out {
        Sib1Out {
            plmns: vec!["262-02".into()],
            tac,
            cell_id,
            scheduling: (0..scheduling)
                .map(|i| SchedOut {
                    period_frames: 16 * (i as u16 + 1),
                    sibs: vec![2 + i as u16],
                })
                .collect(),
            ..Default::default()
        }
    }

    fn gsm(priority: Option<u8>) -> OtherCarrier {
        OtherCarrier {
            system: OtherSystem::Gsm,
            channel: 10,
            priority,
            ..Default::default()
        }
    }

    /// A cell that schedules two system information blocks, has an LTE priority above the UMTS and GSM priorities and
    /// keeps its identity shows no sign; the generator's scene has this shape.
    #[test]
    fn a_clean_cell_shows_no_sign() {
        let c = LteCell {
            sib1: Some(sib1(4, 100, 200)),
            identity_first: Some(IdentityOut {
                plmn: "262-02".into(),
                tac: 100,
                cell_id: 200,
            }),
            sib3: Some(Sib3Out {
                priority: 5,
                ..Default::default()
            }),
            sib5_inter_frequencies: Some(vec![InterOut {
                priority: Some(6),
                ..Default::default()
            }]),
            other_carriers: vec![gsm(Some(1))],
            ..Default::default()
        };
        assert!(signs(&c).is_empty());
        assert!(flags(&signs(&c)).is_empty());
        assert!(mask(&c).is_empty());
    }

    /// SIB1 schedules fewer than two system information blocks: Rayhunter's incomplete-SIB sign.
    #[test]
    fn an_sib1_with_fewer_than_two_scheduled_blocks_is_incomplete() {
        let mut c = LteCell {
            sib1: Some(sib1(1, 100, 200)),
            ..Default::default()
        };
        let s = signs(&c);
        assert_eq!(flags(&s), CellSigns::INCOMPLETE_SIB);
        assert_eq!(mask(&c), flags(&s));
        assert_eq!(text(&s), "SIB1 schedules 1 system information message");
        c.sib1 = Some(sib1(0, 100, 200));
        assert_eq!(mask(&c), CellSigns::INCOMPLETE_SIB);
        assert_eq!(text(&signs(&c)), "SIB1 schedules no system information message");
        c.sib1 = Some(sib1(2, 100, 200));
        assert!(signs(&c).is_empty());
        assert!(mask(&c).is_empty());
    }

    /// A GSM or UMTS carrier with a priority above every LTE priority: the SIB6/7 downgrade. An equal priority or a lower
    /// one is no sign; a CDMA2000 or NR priority does not count.
    #[test]
    fn a_legacy_priority_above_the_lte_priority_is_a_downgrade() {
        let c = |lte: Option<u8>, legacy: Option<u8>| LteCell {
            sib3: lte.map(|priority| Sib3Out {
                priority,
                ..Default::default()
            }),
            other_carriers: vec![gsm(legacy)],
            ..Default::default()
        };
        let s = signs(&c(Some(3), Some(7)));
        assert_eq!(flags(&s), CellSigns::SIB7_DOWNGRADE);
        assert_eq!(mask(&c(Some(3), Some(7))), flags(&s));
        assert_eq!(text(&s), "GSM at reselection priority 7 over LTE at priority 3");
        assert!(signs(&c(Some(7), Some(7))).is_empty());
        assert!(signs(&c(Some(7), Some(3))).is_empty());
        // An SIB5 carrier counts as an LTE priority too.
        let mut c5 = c(Some(2), Some(7));
        c5.sib3 = None;
        c5.sib5_inter_frequencies = Some(vec![InterOut {
            priority: Some(8),
            ..Default::default()
        }]);
        assert!(signs(&c5).is_empty());
        // No LTE priority read yet: a priority of 0 is no sign; a higher one is the informational case.
        assert!(signs(&c(None, Some(0))).is_empty());
        let none = signs(&c(None, Some(2)));
        assert_eq!(flags(&none), CellSigns::SIB7_DOWNGRADE);
        assert_eq!(text(&none), "GSM at reselection priority 2 and no LTE priority");
        // UMTS counts, NR and CDMA2000 do not.
        let mut umts = c(Some(1), Some(0));
        umts.other_carriers = vec![OtherCarrier {
            system: OtherSystem::UmtsFdd,
            channel: 10563,
            priority: Some(4),
            ..Default::default()
        }];
        let s = signs(&umts);
        assert_eq!(text(&s), "UMTS at reselection priority 4 over LTE at priority 1");
        for system in [OtherSystem::Nr, OtherSystem::Cdma2000Hrpd, OtherSystem::Cdma2000OneX] {
            let mut other = c(Some(1), Some(0));
            other.other_carriers = vec![OtherCarrier {
                system,
                channel: 1,
                priority: Some(9),
                ..Default::default()
            }];
            assert!(signs(&other).is_empty());
        }
    }

    /// A network, area or cell identity other than the first read: the identity-changed sign.
    #[test]
    fn an_identity_change_is_a_sign() {
        let first = IdentityOut {
            plmn: "262-02".into(),
            tac: 100,
            cell_id: 200,
        };
        let mut c = LteCell {
            sib1: Some(sib1(2, 100, 200)),
            identity_first: Some(first),
            ..Default::default()
        };
        assert!(signs(&c).is_empty());
        for (tac, cell_id, plmn) in [(101, 200, "262-02"), (100, 201, "262-02"), (100, 200, "262-01")] {
            c.sib1 = Some(Sib1Out {
                plmns: vec![plmn.into()],
                tac,
                cell_id,
                ..sib1(2, tac, cell_id)
            });
            let s = signs(&c);
            assert_eq!(flags(&s), CellSigns::IDENTITY_CHANGED);
            assert_eq!(mask(&c), flags(&s));
            assert_eq!(
                text(&s),
                format!("identity {plmn} TAC {tac} cell {cell_id} changed from 262-02 TAC 100 cell 200")
            );
        }
    }
}
