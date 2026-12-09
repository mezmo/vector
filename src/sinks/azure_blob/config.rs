use std::collections::BTreeMap;
use std::sync::Arc;

use azure_storage_blob::BlobContainerClient;
use tower::ServiceBuilder;
use vector_lib::{
    codecs::{JsonSerializerConfig, NewlineDelimitedEncoderConfig, encoding::Framer},
    configurable::configurable_component,
    sensitive_string::SensitiveString,
};
use vrl::value::Value;

use super::request_builder::AzureBlobRequestOptions;
use crate::mezmo::user_trace::MezmoLoggingService;
use crate::{
    Result,
    codecs::{Encoder, EncodingConfigWithFraming, SinkType, Transformer},
    config::{
        AcknowledgementsConfig, DataType, GenerateConfig, Input, ProxyConfig, SinkConfig,
        SinkContext,
    },
    sinks::{
        Healthcheck, VectorSink,
        azure_common::{
            self, config::AzureBlobRetryLogic, service::AzureBlobService, sink::AzureBlobSink,
        },
        util::{
            BatchConfig, BulkSizeBasedDefaultBatchSettings, Compression, ServiceBuilderExt,
            TowerRequestConfig, partitioner::KeyPartitioner, service::TowerRequestConfigDefaults,
        },
    },
    ssrf::{self, GuardMode},
    template::Template,
};
use mezmo::{user_log_error, user_trace::MezmoUserLog};

// MEZMO: added dependencies for s3-sink file consolidation
use crate::sinks::azure_blob::file_consolidator_async::{
    FileConsolidationConfig, FileConsolidatorAsync,
};
use gethostname::gethostname;

#[derive(Clone, Copy, Debug)]
pub struct AzureBlobTowerRequestConfigDefaults;

impl TowerRequestConfigDefaults for AzureBlobTowerRequestConfigDefaults {
    const RATE_LIMIT_NUM: u64 = 250;
}

/// Configuration for the `azure_blob` sink.
#[configurable_component(sink(
    "azure_blob",
    "Store your observability data in Azure Blob Storage."
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct AzureBlobSinkConfig {
    /// The Azure Blob Storage Account connection string.
    ///
    /// Authentication with an access key or shared access signature (SAS)
    /// are supported authentication methods. If using a non-account SAS,
    /// healthchecks will fail and will need to be disabled by setting
    /// `healthcheck.enabled` to `false` for this sink
    ///
    /// When generating an account SAS, the following are the minimum required option
    /// settings for Vector to access blob storage and pass a health check.
    /// | Option                 | Value              |
    /// | ---------------------- | ------------------ |
    /// | Allowed services       | Blob               |
    /// | Allowed resource types | Container & Object |
    /// | Allowed permissions    | Read & Create      |
    #[configurable(metadata(
        docs::examples = "DefaultEndpointsProtocol=https;AccountName=mylogstorage;AccountKey=storageaccountkeybase64encoded;EndpointSuffix=core.windows.net"
    ))]
    #[configurable(metadata(
        docs::examples = "BlobEndpoint=https://mylogstorage.blob.core.windows.net/;SharedAccessSignature=generatedsastoken"
    ))]
    pub connection_string: SensitiveString,

    /// The Azure Blob Storage Account container name.
    #[configurable(metadata(docs::examples = "my-logs"))]
    pub(super) container_name: String,

    /// A prefix to apply to all blob keys.
    ///
    /// Prefixes are useful for partitioning objects, such as by creating a blob key that
    /// stores blobs under a particular directory. If using a prefix for this purpose, it must end
    /// in `/` to act as a directory path. A trailing `/` is **not** automatically added.
    #[configurable(metadata(docs::examples = "date/%F/hour/%H/"))]
    #[configurable(metadata(docs::examples = "year=%Y/month=%m/day=%d/"))]
    #[configurable(metadata(
        docs::examples = "kubernetes/{{ metadata.cluster }}/{{ metadata.application_name }}/"
    ))]
    #[serde(default = "default_blob_prefix")]
    pub blob_prefix: Template,

    /// The timestamp format for the time component of the blob key.
    ///
    /// By default, blob keys are appended with a timestamp that reflects when the blob are sent to
    /// Azure Blob Storage, such that the resulting blob key is functionally equivalent to joining
    /// the blob prefix with the formatted timestamp, such as `date=2022-07-18/1658176486`.
    ///
    /// This would represent a `blob_prefix` set to `date=%F/` and the timestamp of Mon Jul 18 2022
    /// 20:34:44 GMT+0000, with the `filename_time_format` being set to `%s`, which renders
    /// timestamps in seconds since the Unix epoch.
    ///
    /// Supports the common [`strftime`][chrono_strftime_specifiers] specifiers found in most
    /// languages.
    ///
    /// When set to an empty string, no timestamp is appended to the blob prefix.
    ///
    /// [chrono_strftime_specifiers]: https://docs.rs/chrono/latest/chrono/format/strftime/index.html#specifiers
    #[configurable(metadata(docs::syntax_override = "strftime"))]
    pub blob_time_format: Option<String>,

    /// Whether or not to append a UUID v4 token to the end of the blob key.
    ///
    /// The UUID is appended to the timestamp portion of the object key, such that if the blob key
    /// generated is `date=2022-07-18/1658176486`, setting this field to `true` results
    /// in an blob key that looks like
    /// `date=2022-07-18/1658176486-30f6652c-71da-4f9f-800d-a1189c47c547`.
    ///
    /// This ensures there are no name collisions, and can be useful in high-volume workloads where
    /// blob keys must be unique.
    pub blob_append_uuid: Option<bool>,

    #[serde(flatten)]
    pub encoding: EncodingConfigWithFraming,

    /// Compression configuration.
    ///
    /// All compression algorithms use the default compression level unless otherwise specified.
    ///
    /// Some cloud storage API clients and browsers handle decompression transparently, so
    /// depending on how they are accessed, files may not always appear to be compressed.
    #[configurable(derived)]
    #[serde(default = "Compression::gzip_default")]
    pub compression: Compression,

    #[configurable(derived)]
    #[serde(default)]
    pub batch: BatchConfig<BulkSizeBasedDefaultBatchSettings>,

    #[configurable(derived)]
    #[serde(default)]
    pub request: TowerRequestConfig<AzureBlobTowerRequestConfigDefaults>,

    #[configurable(derived)]
    #[serde(
        default,
        deserialize_with = "crate::serde::bool_or_struct",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub(super) acknowledgements: AcknowledgementsConfig,

    // MEZMO: added configuration for azure-sink file consolidation
    #[configurable(derived)]
    #[serde(default)]
    pub file_consolidation_config: FileConsolidationConfig,

    /// allow the customer to specify tags to be added to the document
    #[configurable(derived)]
    #[configurable(metadata(docs::additional_props_description = "A blob index tag."))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<BTreeMap<String, String>>,

    /// Whether the sink may connect to loopback, private, link-local and reserved addresses.
    ///
    /// Set only by the platform for its own internal sinks. It is never exposed in
    /// tenant-facing configuration.
    #[configurable(metadata(docs::hidden))]
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub allow_internal_destinations: bool,
}

pub fn default_blob_prefix() -> Template {
    Template::try_from(DEFAULT_KEY_PREFIX).unwrap()
}

impl GenerateConfig for AzureBlobSinkConfig {
    fn generate_config() -> toml::Value {
        toml::Value::try_from(Self {
            connection_string: String::from("DefaultEndpointsProtocol=https;AccountName=some-account-name;AccountKey=some-account-key;").into(),
            container_name: String::from("logs"),
            blob_prefix: default_blob_prefix(),
            blob_time_format: Some(String::from("%s")),
            blob_append_uuid: Some(true),
            encoding: (Some(NewlineDelimitedEncoderConfig::new()), JsonSerializerConfig::default()).into(),
            compression: Compression::gzip_default(),
            batch: BatchConfig::default(),
            request: TowerRequestConfig::default(),
            acknowledgements: Default::default(),
            file_consolidation_config: Default::default(),
            tags: Default::default(),
            allow_internal_destinations: false,
        })
        .unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "azure_blob")]
impl SinkConfig for AzureBlobSinkConfig {
    async fn build(&self, cx: SinkContext) -> Result<(VectorSink, Healthcheck)> {
        let guard_mode = if self.allow_internal_destinations {
            GuardMode::Off
        } else {
            ssrf::user_sink_guard_mode_from_env()
        };
        let client = azure_common::config::build_client(
            self.connection_string.clone().into(),
            self.container_name.clone(),
            guard_mode,
            cx.proxy(),
        )
        .map_err(|err| {
            user_log_error!(cx.mezmo_ctx, Value::from(format!("{err}")));
        })
        .ok();

        let healthcheck = azure_common::config::build_healthcheck(
            self.container_name.clone(),
            client.clone(),
            cx.clone(),
        )?;
        let sink = self.build_processor(client, cx, guard_mode)?;
        Ok((sink, healthcheck))
    }

    fn input(&self) -> Input {
        Input::new(self.encoding.config().1.input_type() & DataType::Log)
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

const DEFAULT_KEY_PREFIX: &str = "blob/%F/";
const DEFAULT_FILENAME_TIME_FORMAT: &str = "%s";
const DEFAULT_FILENAME_APPEND_UUID: bool = true;

impl AzureBlobSinkConfig {
    pub fn build_processor(
        &self,
        client: Option<Arc<BlobContainerClient>>,
        cx: SinkContext,
        guard_mode: GuardMode,
    ) -> crate::Result<VectorSink> {
        let proxy = cx.proxy().clone();
        let request_limits = self.request.into_settings();
        let service = ServiceBuilder::new()
            .settings(request_limits, AzureBlobRetryLogic)
            .service(MezmoLoggingService::new(
                AzureBlobService::new(client),
                cx.mezmo_ctx,
            ));

        // Configure our partitioning/batching.
        let batcher_settings = self.batch.into_batcher_settings()?;

        let blob_time_format = self
            .blob_time_format
            .as_ref()
            .cloned()
            .unwrap_or_else(|| DEFAULT_FILENAME_TIME_FORMAT.into());
        let blob_append_uuid = self
            .blob_append_uuid
            .unwrap_or(DEFAULT_FILENAME_APPEND_UUID);

        let (framer, serializer) = self.encoding.build(SinkType::MessageBased)?;
        let transformer =
            Transformer::new_with_mezmo_reshape(self.encoding.transformer(), Some(&serializer));
        let encoder = Encoder::<Framer>::new(framer, serializer);

        let request_options = AzureBlobRequestOptions {
            container_name: self.container_name.clone(),
            blob_time_format,
            blob_append_uuid,
            encoder: (transformer, encoder),
            compression: self.compression,
            tags: self.tags.clone(),
        };

        // MEZMO: added new file consolidation process for azure blobs
        let consolidation_process = self.build_consolidation_process(guard_mode, proxy);

        let sink = AzureBlobSink::new(
            service,
            request_options,
            self.key_partitioner()?,
            batcher_settings,
            consolidation_process,
        );

        Ok(VectorSink::from_event_streamsink(sink))
    }

    pub fn key_partitioner(&self) -> crate::Result<KeyPartitioner> {
        Ok(KeyPartitioner::new(self.blob_prefix.clone(), None))
    }

    // MEZMO: added process to define setup for azure-blob-sink file consolidation
    fn build_consolidation_process(
        &self,
        guard_mode: GuardMode,
        proxy: ProxyConfig,
    ) -> Option<FileConsolidatorAsync> {
        // we can perform consolidation assuming that the process itself is requested via the configuration
        // we only want to handle this process on the primary instance of the statefulset
        // so we don't have to worry about contention between instances of sinks
        let host_name = gethostname().into_string().unwrap();
        if !host_name.ends_with("-0") || !self.file_consolidation_config.enabled {
            info!(
                message = "azure-blob-sink file consolidation process disabled",
                host_name,
                config.enabled = self.file_consolidation_config.enabled,
            );
            return None;
        } else {
            info!(
                message = "azure-blob-sink file consolidation enabled",
                host_name,
                config.enabled = self.file_consolidation_config.enabled,
            );
        }

        // grab the connection options and config so we can return a new FileConsolidator
        let consolidator = FileConsolidatorAsync::new(
            Some(self.connection_string.clone()),
            self.container_name.clone(),
            self.file_consolidation_config.clone(),
            guard_mode,
            proxy,
        );
        Some(consolidator)
    }
}
