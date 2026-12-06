use base64::Engine;
use r402_svm::inspect::{Terms, inspect};
use r402_svm::programs::{
    COMPUTE_BUDGET_PROGRAM, MEMO_PROGRAM, TOKEN_PROGRAM, associated_token_address,
    encode_compute_unit_limit, encode_compute_unit_price, encode_transfer_checked,
};
use r402_svm::transaction::{DecodedTransaction, decode};
use r402_svm::wire::Leg;
use solana_address::Address;
use solana_hash::Hash;
use solana_keypair::Keypair;
use solana_keypair::Signer;
use solana_message::VersionedMessage;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction::{AccountMeta, Instruction};

pub(crate) const fn unique(byte: u8) -> Address {
    Address::new_from_array([byte; 32])
}

pub(crate) struct Ctx {
    pub(crate) fee: Keypair,
    pub(crate) payer: Keypair,
    pub(crate) merchant: Address,
    pub(crate) mint: Address,
    pub(crate) hash: Hash,
    pub(crate) amount: u64,
    pub(crate) decimals: u8,
    pub(crate) memo: &'static [u8],
}

impl Ctx {
    pub(crate) fn new() -> Self {
        Self {
            fee: Keypair::new(),
            payer: Keypair::new(),
            merchant: unique(11),
            mint: unique(22),
            hash: Hash::new_from_array([7; 32]),
            amount: 1_000_000,
            decimals: 6,
            memo: b"invoice-1",
        }
    }

    pub(crate) fn fee_address(&self) -> Address {
        self.fee.pubkey()
    }

    pub(crate) fn payer_address(&self) -> Address {
        self.payer.pubkey()
    }

    pub(crate) fn merchant_ata(&self) -> Address {
        associated_token_address(&self.merchant, &self.mint, &TOKEN_PROGRAM).unwrap()
    }

    pub(crate) fn payer_ata(&self) -> Address {
        associated_token_address(&self.payer_address(), &self.mint, &TOKEN_PROGRAM).unwrap()
    }

    pub(crate) fn terms(&self) -> Terms {
        Terms {
            amount: self.amount,
            legs: vec![Leg {
                owner: self.merchant,
                amount: self.amount,
                primary: true,
                ata_creation_required: false,
            }],
            asset: self.mint,
            memo: Some(self.memo.to_vec()),
            fee_payer: self.fee_address(),
            signers: vec![self.fee_address()],
            max_priority_fee_micro_lamports: 10_000,
            max_compute_units: 400_000,
            max_required_signatures: 4,
            max_splits: 0,
            ata_creation_sponsored: false,
            preflight: Vec::new(),
            postflight: Vec::new(),
        }
    }

    pub(crate) fn transfer(&self, amount: u64, decimals: u8) -> Instruction {
        self.transfer_to(
            self.merchant_ata(),
            amount,
            decimals,
            self.payer_address(),
            self.mint,
            TOKEN_PROGRAM,
        )
    }

    pub(crate) fn transfer_to(
        &self,
        destination: Address,
        amount: u64,
        decimals: u8,
        authority: Address,
        mint: Address,
        program: Address,
    ) -> Instruction {
        Instruction {
            program_id: program,
            accounts: vec![
                AccountMeta::new(self.payer_ata(), false),
                AccountMeta::new_readonly(mint, false),
                AccountMeta::new(destination, false),
                AccountMeta::new_readonly(authority, true),
            ],
            data: encode_transfer_checked(amount, decimals).to_vec(),
        }
    }

    pub(crate) fn memo(&self) -> Instruction {
        Instruction {
            program_id: MEMO_PROGRAM,
            accounts: Vec::new(),
            data: self.memo.to_vec(),
        }
    }
}

pub(crate) fn limit(units: u32) -> Instruction {
    Instruction {
        program_id: COMPUTE_BUDGET_PROGRAM,
        accounts: Vec::new(),
        data: encode_compute_unit_limit(units).to_vec(),
    }
}

pub(crate) fn price(price: u64) -> Instruction {
    Instruction {
        program_id: COMPUTE_BUDGET_PROGRAM,
        accounts: Vec::new(),
        data: encode_compute_unit_price(price).to_vec(),
    }
}

pub(crate) fn good_instructions(ctx: &Ctx) -> Vec<Instruction> {
    vec![
        limit(100_000),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ]
}

pub(crate) fn assemble(ctx: &Ctx, instructions: &[Instruction], v0: bool) -> VersionedTransaction {
    assemble_with(ctx, instructions, v0, &[])
}

pub(crate) fn assemble_with(
    ctx: &Ctx,
    instructions: &[Instruction],
    v0: bool,
    extra_signers: &[&Keypair],
) -> VersionedTransaction {
    let message = if v0 {
        VersionedMessage::V0(
            solana_message::v0::Message::try_compile(
                &ctx.fee_address(),
                instructions,
                &[],
                ctx.hash.clone(),
            )
            .unwrap(),
        )
    } else {
        VersionedMessage::Legacy(solana_message::Message::new_with_blockhash(
            instructions,
            Some(&ctx.fee_address()),
            &ctx.hash,
        ))
    };
    let mut signers = vec![&ctx.fee, &ctx.payer];
    signers.extend_from_slice(extra_signers);
    VersionedTransaction::try_new(message, &signers).unwrap()
}

pub(crate) fn encoded(ctx: &Ctx, instructions: &[Instruction], v0: bool) -> String {
    base64::engine::general_purpose::STANDARD
        .encode(wincode::serialize(&assemble(ctx, instructions, v0)).unwrap())
}

pub(crate) fn decode_good(ctx: &Ctx, instructions: &[Instruction], v0: bool) -> DecodedTransaction {
    decode(&encoded(ctx, instructions, v0)).unwrap()
}

pub(crate) fn run(
    ctx: &Ctx,
    instructions: &[Instruction],
    terms: &Terms,
) -> Result<r402_svm::inspect::Inspection, r402_core::error::Rejection> {
    inspect(&decode_good(ctx, instructions, true), terms)
}

pub(crate) fn assert_rejection(
    result: Result<r402_svm::inspect::Inspection, r402_core::error::Rejection>,
    code: r402_svm::error::SvmErrorCode,
) {
    let err = result.unwrap_err();
    assert!(err.is(&code), "got {}", err.code());
}
