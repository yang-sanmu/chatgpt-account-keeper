//! TOTP 动态口令、IMAP 接码邮箱（`async-imap` + `mail-parser`）与 `reqwest` 账号套餐/优惠查询。

pub mod account_plan;
pub mod imap;
pub mod otp_parser;
pub mod totp;

pub use account_plan::{
    account_id_from_token, classify_campaigns, is_promo_eligibility, merge_partial_eligibility,
    parse_account_plan, promo_for_discount, CampaignCheck, ParsedAccountPlan, PlanCheckOutcome,
    PlanClient, PromoCheckOutcome, ACCOUNTS_CHECK_PATH, PROMO_BOTH, PROMO_CAMPAIGNS,
    PROMO_FREE_TRIAL, PROMO_HALF_PRICE, PROMO_NONE,
};
pub use imap::{
    select_target_folders, test_imap_connection, ImapConfig, MailTestResultDto,
    SharedInboxCoordinator, SharedInboxRegistry, WaitOtpRequest,
};
pub use otp_parser::{
    extract_openai_otp, is_openai_auth_message, matches_recipient, normalize_email_address,
    parse_raw_email, strip_html, ParsedEmail,
};
pub use totp::{
    decode_base32, generate_totp, generate_totp_now, normalize_totp_secret, totp_seconds_remaining,
    TotpAlgorithm,
};
