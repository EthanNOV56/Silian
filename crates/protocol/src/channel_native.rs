//! Channel-agnostic moderation, rich outbound media, and social feed protocol types
//! re-exported from `silian-channel-api`.

pub use silian_channel_api::{
    AdminChannelAdminAuditsQuery, AdminSocialFeedAuditsQuery, AdminSocialFeedPreviewReq,
    CardRefData, ChannelAdapter, ChannelAdminConfig, ChannelCapabilities, ChannelConnectionStatus,
    ChannelControl, ChannelDescriptor, ChannelError, ChannelGroupRole, ChannelKind,
    ChannelProxyConfig, FetchedMediaPayload, GroupMemberInfo, GroupRole, OutboundMediaConfig,
    OutboundMediaHotConfig, OutboundSegment, SocialFeedCommentView, SocialFeedConfig,
    SocialFeedPostView,
};
