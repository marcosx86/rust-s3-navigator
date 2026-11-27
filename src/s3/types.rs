use crate::config::{ChecksumMode, ProfileTestResult};

/// Outcome of probing an S3 endpoint/profile.
pub type S3ProbeReport = ProfileTestResult;

pub fn map_checksum_request(mode: ChecksumMode) -> aws_sdk_s3::config::RequestChecksumCalculation {
    match mode {
        ChecksumMode::WhenRequired => aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired,
        ChecksumMode::WhenSupported => {
            aws_sdk_s3::config::RequestChecksumCalculation::WhenSupported
        }
    }
}

pub fn map_checksum_response(mode: ChecksumMode) -> aws_sdk_s3::config::ResponseChecksumValidation {
    match mode {
        ChecksumMode::WhenRequired => aws_sdk_s3::config::ResponseChecksumValidation::WhenRequired,
        ChecksumMode::WhenSupported => {
            aws_sdk_s3::config::ResponseChecksumValidation::WhenSupported
        }
    }
}
