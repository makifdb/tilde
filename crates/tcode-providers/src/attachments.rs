//! Shared per-request attachment budgeting across provider wires.
//!
//! All providers keep the newest images that fit the request image-count and
//! base64 byte budgets and replace older or unsupported attachments with a
//! visible omission note, so an image-heavy transcript cannot blow a model's
//! context window or request-size limit on any provider.

use tcode_core::{AttachmentBlock, Message, Modality, Role};

pub(crate) const MAX_REQUEST_IMAGES: usize = 16;
pub(crate) const MAX_REQUEST_ATTACHMENT_BASE64_BYTES: usize = 20 * 1024 * 1024;
const IMAGE_NO_VISION_REASON: &str = "model does not support vision";
const DOCUMENT_NO_SUPPORT_REASON: &str = "model does not support document input";
const IMAGE_BUDGET_REASON: &str = "request image budget reached";
const DOCUMENT_BUDGET_REASON: &str = "request size budget reached";
const MEDIA_BUDGET_REASON: &str = "request size budget reached";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachmentDecision {
    Keep,
    OmitUnsupported,
    OmitBudget,
}

#[derive(Default)]
pub(crate) struct Omissions {
    images_unsupported: usize,
    images_budget: usize,
    documents_unsupported: usize,
    documents_budget: usize,
    media_budget: usize,
}

impl Omissions {
    pub(crate) fn record(&mut self, modality: Modality, decision: AttachmentDecision) {
        match (modality, decision) {
            (Modality::Image, AttachmentDecision::OmitUnsupported) => self.images_unsupported += 1,
            (Modality::Image, AttachmentDecision::OmitBudget) => self.images_budget += 1,
            (Modality::Document, AttachmentDecision::OmitUnsupported) => {
                self.documents_unsupported += 1
            }
            (Modality::Document, AttachmentDecision::OmitBudget) => self.documents_budget += 1,
            (_, AttachmentDecision::OmitBudget) => self.media_budget += 1,
            _ => {}
        }
    }

    pub(crate) fn append_to(&self, text: &mut String) {
        for (kind, count, reason) in [
            ("image", self.images_unsupported, IMAGE_NO_VISION_REASON),
            ("image", self.images_budget, IMAGE_BUDGET_REASON),
            (
                "document",
                self.documents_unsupported,
                DOCUMENT_NO_SUPPORT_REASON,
            ),
            ("document", self.documents_budget, DOCUMENT_BUDGET_REASON),
            ("attachment", self.media_budget, MEDIA_BUDGET_REASON),
        ] {
            if count > 0 {
                push_text_line(text, &omission_line(kind, count, reason));
            }
        }
    }

    /// Returns the visible omission note for these counts, if anything was omitted.
    pub(crate) fn note(&self) -> Option<String> {
        let mut out = String::new();
        self.append_to(&mut out);
        (!out.is_empty()).then_some(out)
    }
}

fn push_text_line(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}

fn omission_line(kind: &str, count: usize, reason: &str) -> String {
    if count == 1 {
        format!("[{kind} omitted: {reason}]")
    } else {
        format!("[{count} {kind}s omitted: {reason}]")
    }
}

pub(crate) fn message_attachments(message: &Message) -> Vec<&AttachmentBlock> {
    if message.role == Role::Tool {
        return message
            .tool_results()
            .flat_map(|result| result.attachments.iter())
            .collect();
    }
    message.attachments().collect()
}

pub(crate) fn plan_attachments(
    messages: &[Message],
    supports_images: bool,
    supports_documents: bool,
) -> Vec<Vec<AttachmentDecision>> {
    plan_attachments_with_budget(
        messages,
        supports_images,
        supports_documents,
        MAX_REQUEST_IMAGES,
        MAX_REQUEST_ATTACHMENT_BASE64_BYTES,
    )
}

pub(crate) fn plan_attachments_with_budget(
    messages: &[Message],
    supports_images: bool,
    supports_documents: bool,
    max_images: usize,
    max_base64_bytes: usize,
) -> Vec<Vec<AttachmentDecision>> {
    let mut decisions: Vec<Vec<AttachmentDecision>> = messages
        .iter()
        .map(|message| vec![AttachmentDecision::Keep; message_attachments(message).len()])
        .collect();
    let mut image_count = 0usize;
    let mut base64_bytes = 0usize;
    for (message_index, message) in messages.iter().enumerate().rev() {
        let attachments = message_attachments(message);
        for (attachment_index, attachment) in attachments.iter().enumerate().rev() {
            let len = attachment.data.len();
            let decision = match attachment.modality() {
                Modality::Image => {
                    if !supports_images {
                        AttachmentDecision::OmitUnsupported
                    } else if image_count >= max_images
                        || base64_bytes.saturating_add(len) > max_base64_bytes
                    {
                        AttachmentDecision::OmitBudget
                    } else {
                        image_count += 1;
                        base64_bytes += len;
                        AttachmentDecision::Keep
                    }
                }
                Modality::Document => {
                    if !supports_documents {
                        AttachmentDecision::OmitUnsupported
                    } else if base64_bytes.saturating_add(len) > max_base64_bytes {
                        AttachmentDecision::OmitBudget
                    } else {
                        base64_bytes += len;
                        AttachmentDecision::Keep
                    }
                }
                modality => {
                    if modality == Modality::Other {
                        AttachmentDecision::Keep
                    } else if base64_bytes.saturating_add(len) > max_base64_bytes {
                        AttachmentDecision::OmitBudget
                    } else {
                        base64_bytes += len;
                        AttachmentDecision::Keep
                    }
                }
            };
            decisions[message_index][attachment_index] = decision;
        }
    }
    decisions
}
