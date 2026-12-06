//! In-process facilitator port adapter.

use r402_core::BoxFuture;
use r402_core::error::{Fault, FaultKind};
use r402_core::settlement::ClaimantKey;
use r402_core::wire::{PaymentRequest, SettleResponse, SupportedResponse, VerifyResponse};
use r402_facilitator::{Facilitator, Outcome, Status};
use r402_server::FacilitatorPort;

/// Adapts an in-process facilitator engine to `FacilitatorPort`.
#[derive(Clone, Debug)]
pub struct InProcess(pub Facilitator);

impl InProcess {
    fn map<T>(reply: r402_facilitator::Reply<T>) -> Result<T, Fault> {
        if matches!(reply.status, Status::Ok | Status::BadRequest) {
            return Ok(reply.body);
        }
        match reply.outcome {
            Outcome::Fault(kind) => Err(Fault::bare(kind)),
            Outcome::Unavailable => Err(Fault::new(FaultKind::Network, "facilitator unavailable")),
            _ => Err(Fault::bare(FaultKind::Network)),
        }
    }
}

impl FacilitatorPort for InProcess {
    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
    ) -> BoxFuture<'a, Result<VerifyResponse, Fault>> {
        Box::pin(async move { Self::map(self.0.verify(request).await) })
    }

    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>> {
        Box::pin(
            async move { Self::map(self.0.settle(request.clone(), Some(claimant.clone())).await) },
        )
    }

    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>> {
        Box::pin(std::future::ready(Self::map(self.0.handle_supported())))
    }
}
