use serde::Serialize;

use super::{ReadBasis, StoreService};
use crate::ShaclGate;

/// Why a publication did not get a SHACL check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum ShaclCause {
    NoShapes,
    ShapesChange,
    Import,
    Rebuild,
    Ungated,
}

impl ShaclCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoShapes => "no-shapes",
            Self::ShapesChange => "shapes-change",
            Self::Import => "import",
            Self::Rebuild => "rebuild",
            Self::Ungated => "ungated",
        }
    }
}

/// The gate's decision for one publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", content = "cause", rename_all = "snake_case")]
pub enum ReceiptKind {
    Checked,
    Marked(ShaclCause),
    NotAWrite,
    Replica,
    Unknown,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(transparent)]
pub struct Receipt(ReceiptKind);

impl Receipt {
    pub const fn kind(self) -> ReceiptKind {
        self.0
    }
}

/// The change a write actually installed. Acknowledging an unchanged commit is a no-op.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WriteEffect {
    #[default]
    NothingPublished,
    Published {
        revision: u64,
        receipt: Receipt,
    },
}

impl WriteEffect {
    pub(crate) fn commit(before: u64, revision: u64, receipt: Receipt) -> Self {
        if before == revision {
            Self::NothingPublished
        } else {
            Self::Published { revision, receipt }
        }
    }
}

// An arbitrary snapshot can carry its base's certificate. Its receipt is readable
// only through `published_receipt`, which takes the engine's installed version.
pub(super) struct PublicationReceipt(Receipt);

impl PublicationReceipt {
    pub(super) const fn new(receipt: Receipt) -> Self {
        Self(receipt)
    }
}

impl StoreService {
    pub fn published_receipt(&self) -> Receipt {
        let snapshot = self.engine.snapshot();
        ReadBasis::of(&snapshot)
            .expect("a store installs its basis before serving")
            .shacl_receipt
            .0
    }

    pub(crate) fn make_receipt(&self, kind: ReceiptKind) -> Receipt {
        match kind {
            ReceiptKind::Unknown | ReceiptKind::Replica => Receipt(kind),
            _ if self.config.shacl_gate == ShaclGate::Off => Receipt(ReceiptKind::Off),
            _ => Receipt(kind),
        }
    }

    pub(super) fn republication_receipt(
        &self,
        before: Option<nrese_engine::TermId>,
        after: Option<nrese_engine::TermId>,
    ) -> Receipt {
        self.make_receipt(if before == after {
            ReceiptKind::NotAWrite
        } else {
            ReceiptKind::Marked(ShaclCause::Rebuild)
        })
    }
}
