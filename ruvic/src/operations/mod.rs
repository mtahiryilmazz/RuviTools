pub mod batch;
pub mod convert;
pub mod extract_audio;
pub mod remux;
pub mod thumbnail;
pub mod trim;

use tokio_util::sync::CancellationToken;

use crate::backend::{BackendCapabilities, MediaBackend};
use crate::domain::conversion_job::{ConversionJob, OperationKind, OperationResult};
use crate::error::RuviResult;
use crate::planner::{plan_conversion, validate_io_paths};
use crate::probe::ProbeService;
use crate::storage::{
    TempOutputGuard, commit_temp_output, create_temp_output_path, ensure_output_parent,
};
use crate::telemetry::CliProgressSink;

pub async fn run_job_pipeline(
    backend: &dyn MediaBackend,
    job: ConversionJob,
    show_progress: bool,
) -> RuviResult<OperationResult> {
    run_job_pipeline_internal(backend, job, show_progress, None).await
}

pub async fn run_job_pipeline_with_sink(
    backend: &dyn MediaBackend,
    job: ConversionJob,
    sink: &dyn crate::backend::ProgressSink,
) -> RuviResult<OperationResult> {
    run_job_pipeline_internal(backend, job, false, Some(sink)).await
}

async fn run_job_pipeline_internal(
    backend: &dyn MediaBackend,
    job: ConversionJob,
    show_progress: bool,
    progress_sink: Option<&dyn crate::backend::ProgressSink>,
) -> RuviResult<OperationResult> {
    validate_io_paths(&job.input, &job.output, job.overwrite)?;

    let probe_svc = ProbeService::new(backend);
    let source_info = probe_svc.probe_file(&job.input).await?;
    let needs_caps = matches!(
        job.kind,
        OperationKind::Convert | OperationKind::ExtractAudio
    ) || (job.kind == OperationKind::Trim && job.reencode);
    let caps = if needs_caps {
        backend.capabilities().await?
    } else {
        BackendCapabilities::default()
    };

    let temp_path = create_temp_output_path(&job.output)?;
    let plan = plan_conversion(job, &source_info, &caps, temp_path.clone())?;

    ensure_output_parent(&plan.final_output, plan.overwrite)?;

    let mut guard = TempOutputGuard::new(temp_path);
    let label = format!("{:?}", plan.operation).to_lowercase();
    let cli_sink = CliProgressSink::new(
        show_progress && progress_sink.is_none(),
        source_info.container.duration_seconds,
        &label,
    );
    let sink = progress_sink.unwrap_or(&cli_sink);
    let report = backend
        .execute(&plan, sink, CancellationToken::new())
        .await?;
    cli_sink.finish();

    let (output_size_bytes, output_probe) = commit_temp_output(
        backend,
        &mut guard,
        &plan.final_output,
        plan.container,
        plan.overwrite,
    )
    .await?;

    Ok(OperationResult {
        ok: true,
        operation: plan.operation,
        input: plan.input.to_string_lossy().into_owned(),
        output: plan.final_output.to_string_lossy().into_owned(),
        container: plan.container.as_str().to_string(),
        output_size_bytes,
        selected_video_encoder: report.selected_video_encoder,
        selected_audio_encoder: report.selected_audio_encoder,
        hwaccel_used: report.hwaccel_used,
        hwaccel_fallback_reason: report.hwaccel_fallback_reason,
        duration_ms: report.duration_ms,
        output_probe,
    })
}
