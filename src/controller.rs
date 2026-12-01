// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2021-2022 Adrian <adrian.eddy at gmail>

use itertools::Itertools;
use qmetaobject::*;
use nalgebra::Vector4;
use std::sync::Arc;
use std::cell::RefCell;
use std::sync::atomic::{ AtomicBool, AtomicU32, AtomicUsize, Ordering::SeqCst };
use std::collections::{ BTreeMap, BTreeSet, HashSet };
use std::str::FromStr;

use qml_video_rs::video_item::MDKVideoItem;

use crate::core;
use crate::core::StabilizationManager;
#[cfg(feature = "opencv")]
use crate::core::calibration::LensCalibrator;
use crate::core::synchronization::{ AutosyncError, AutosyncProcess, AutosyncResult };
use crate::core::stabilization::KernelParamsFlags;
use crate::core::synchronization;
use crate::core::keyframes::*;
use crate::core::filesystem;
use crate::rendering;
use crate::util;
use crate::wrap_simple_method;
use crate::rendering::VideoProcessor;
use crate::ui::components::TimelineGyroChart::TimelineGyroChart;
use crate::ui::components::TimelineAudioWaveform::TimelineAudioWaveform;
use crate::ui::components::TimelineKeyframesView::TimelineKeyframesView;
use crate::ui::components::FrequencyGraph::FrequencyGraph;
use crate::qt_gpu::qrhi_undistort;

#[derive(Default, SimpleListItem)]
struct OffsetItem {
    pub timestamp_us: i64,
    pub offset_ms: f64,
    pub linear_offset_ms: f64,
}

#[derive(Default, SimpleListItem)]
struct CalibrationItem {
    pub timestamp_us: i64,
    pub sharpness: f64,
    pub is_forced: bool,
}

#[derive(Default, QObject)]
pub struct Controller {
    base: qt_base_class!(trait QObject),

    init_player: qt_method!(fn(&self, player: QJSValue)),
    reset_player: qt_method!(fn(&self, player: QJSValue)),
    load_video: qt_method!(fn(&self, url: QUrl, player: QJSValue)),
    video_file_loaded: qt_method!(fn(&self, player: QJSValue)),
    load_telemetry: qt_method!(fn(&self, url: QUrl, is_video: bool, player: QJSValue, sample_index: i32, project_version: u32)),
    load_lens_profile: qt_method!(fn(&mut self, url_or_id: QString)),
    reset_lens_profile: qt_method!(fn(&mut self)),
    load_focal_length_profile: qt_method!(fn(&mut self, focal_length_35mm: f64)),
    restore_lens_profile: qt_method!(fn(&mut self)),
    clear_lens_profile: qt_method!(fn(&mut self)),
    get_preset_contents: qt_method!(fn(&mut self, url_or_id: QString) -> QString),
    export_lens_profile: qt_method!(fn(&mut self, url: QUrl, info: QJsonObject, upload: bool) -> bool),
    export_lens_profile_filename: qt_method!(fn(&mut self, info: QJsonObject) -> QString),

    set_of_method: qt_method!(fn(&self, v: u32)),
    start_autosync: qt_method!(fn(&mut self, timestamps_fract: String, sync_params: String, mode: String)),
    update_chart: qt_method!(fn(&self, chart: QJSValue, series: String) -> bool),

    // ---- External audio ----
    /// Imports an audio file and hands the decoded track to the waveform lane.
    import_external_audio: qt_method!(fn(&mut self, url: QUrl)),
    /// Imports from a URL already in text form - used when reopening a project.
    /// Returns `true` if the track was loaded.
    /// Imports from a URL string, as stored in the `.gyroflow` file.
    ///
    /// `pending_offset_ms` is applied once decoding finishes, so the project can
    /// restore its offset without waiting for the file.
    import_external_audio_url: qt_method!(fn(&mut self, url: QString, pending_offset_ms: f64)),
    /// Emitted when an import finishes. `offset_ms` is the value the interface
    /// should put on the slider; `ok` is false when the file could not be read.
    external_audio_imported: qt_signal!(ok: bool, offset_ms: f64),
    /// True while a track is being decoded.
    external_audio_loading: qt_property!(bool; NOTIFY external_audio_loading_changed),
    external_audio_loading_changed: qt_signal!(),
    /// Fills the timeline lane with the loaded track. Called from QML after
    /// `external_audio_imported`, so the item pointer is resolved on the UI thread.
    refresh_audio_waveform: qt_method!(fn(&self, waveform: QJSValue)),
    /// Removes the imported track.
    clear_external_audio: qt_method!(fn(&mut self, waveform: QJSValue)),
    /// URL of the loaded track, in the internal format (serializable in the project).
    get_external_audio_url: qt_method!(fn(&self) -> QString),
    /// Sample rate of the loaded track, or 0.
    get_external_audio_sample_rate: qt_method!(fn(&self) -> u32),
    /// Track offset in seconds, or 0.
    get_external_audio_offset: qt_method!(fn(&self) -> f64),
    /// Whether format preservation is on (default `true`).
    get_external_audio_preserve_format: qt_method!(fn(&self) -> bool),
    /// Sets the track offset, in seconds (`t_audio = t_video + offset`).
    set_external_audio_offset: qt_method!(fn(&mut self, offset_seconds: f64)),
    /// Enables/disables preserving the original audio format on export.
    set_external_audio_preserve_format: qt_method!(fn(&mut self, preserve: bool)),
    /// Computes the offset by correlating vibration in the audio and in the gyro.
    ///
    /// Returns JSON with `offset_seconds` and `confidence` (0..1), or an empty
    /// string if there is not enough data.
    /// Starts the auto-sync. The STFT over the whole track takes seconds, so it
    /// runs off the UI thread; the result arrives in `external_audio_synced`.
    auto_sync_external_audio: qt_method!(fn(&mut self, auto_band: bool, band_lo_hz: f64, band_hi_hz: f64, highpass_hz: f64)),
    /// Auto-sync result as JSON, or an empty string when there was not enough data.
    external_audio_synced: qt_signal!(result: QString),
    /// True while the auto-sync is running, for the UI to show a spinner.
    external_audio_syncing: qt_property!(bool; NOTIFY external_audio_syncing_changed),
    external_audio_syncing_changed: qt_signal!(),
    /// Format preservation status for an output extension.
    ///
    /// Returns JSON with `status` (`preserved` | `mismatch` | `downgrade`),
    /// `codec`, and - on conflict - `suggested_extension`. The UI uses this to
    /// warn *before* the export, never after.
    get_external_audio_format_status: qt_method!(fn(&self, extension: QString) -> QString),
    /// Prepares the aligned audio for the preview player, off the UI thread.
    /// The url arrives in `external_audio_preview_ready`; nothing is written
    /// when the file is already current for the offset in effect.
    prepare_external_audio_preview: qt_method!(fn(&mut self)),
    /// Url of the aligned file, or empty when it could not be produced.
    /// `rewritten` is true when a new file was just written, which is when the
    /// player has to pick it up again.
    external_audio_preview_ready: qt_signal!(url: QString, rewritten: bool),
    /// True while the aligned file is being written.
    external_audio_preparing: qt_property!(bool; NOTIFY external_audio_preparing_changed),
    external_audio_preparing_changed: qt_signal!(),
    /// Audio codec that preserves the loaded track, as one of the labels of the
    /// codec combo box. Empty when no track is loaded.
    get_external_audio_recommended_codec: qt_method!(fn(&self) -> QString),
    /// Detected format of the loaded track as JSON, for the interface to build a
    /// translated summary: `{ sample_rate, channels, source_format }`. Empty when
    /// no track is loaded.
    get_external_audio_info: qt_method!(fn(&self) -> QString),
    /// Path of the loaded track, or an empty string.
    get_external_audio_path: qt_method!(fn(&self) -> QString),
    /// Emitted when a track is loaded or removed.
    external_audio_changed: qt_signal!(),
    update_frequency_graph: qt_method!(fn(&self, graph: QJSValue, idx: usize, ts: f64, sr: f64, fft_size: usize)),
    update_keyframes_view: qt_method!(fn(&self, kfview: QJSValue)),
    rolling_shutter_estimated: qt_signal!(rolling_shutter: f64),
    lens_delay_estimated: qt_signal!(delay_frames: i32, correlation: f64),
    estimate_bias: qt_method!(fn(&self, timestamp_fract: QString)),
    bias_estimated: qt_signal!(bx: f64, by: f64, bz: f64),
    orientation_guessed: qt_signal!(orientation: QString),
    get_optimal_sync_points: qt_method!(fn(&mut self, target_sync_points: usize, initial_offset: f64) -> QString),

    start_autocalibrate: qt_method!(fn(&self, max_points: usize, every_nth_frame: usize, iterations: usize, max_sharpness: f64, custom_timestamp_ms: f64, no_marker: bool)),

    telemetry_loaded: qt_signal!(is_main_video: bool, filename: QString, camera: QString, additional_data: QJsonObject),
    lens_profile_loaded: qt_signal!(lens_json: QString, filepath: QString, checksum: QString),

    set_smoothing_method: qt_method!(fn(&self, index: usize) -> QJsonArray),
    get_smoothing_max_angles: qt_method!(fn(&self) -> QJsonArray),
    get_smoothing_status: qt_method!(fn(&self) -> QJsonArray),
    set_smoothing_param: qt_method!(fn(&self, name: QString, val: f64)),
    set_horizon_lock: qt_method!(fn(&self, lock_percent: f64, roll: f64, lock_pitch: bool, pitch: f64, automatic_lock: bool, turn_threshold: f64, turn_smoothing_ms: f64, turn_multiplier: f64, tilt_accel_limit: f64)),
    get_turn_speed: qt_method!(fn(&self, timestamp_ms: f64) -> f64),
    get_x_angle: qt_method!(fn(&self, timestamp_ms: f64) -> f64),
    set_use_gravity_vectors: qt_method!(fn(&self, v: bool)),
    set_horizon_lock_integration_method: qt_method!(fn(&self, v: i32)),
    set_preview_resolution: qt_method!(fn(&mut self, target_height: i32, player: QJSValue)),
    set_processing_resolution: qt_method!(fn(&mut self, target_height: i32)),
    set_background_color: qt_method!(fn(&self, color: QString, player: QJSValue)),
    set_integration_method: qt_method!(fn(&self, index: usize)),

    // ---- Color LUT ----
    /// Loads a `.cube` file. Emits `color_lut_changed` with the outcome.
    load_color_lut: qt_method!(fn(&mut self, url: QUrl)),
    /// Loads from a URL already in text form, as stored in a project file.
    load_color_lut_url: qt_method!(fn(&mut self, url: QString)),
    /// Removes the loaded LUT.
    clear_color_lut: qt_method!(fn(&mut self)),
    /// Emitted after a load or clear. `error` is empty on success, and holds a
    /// message meant to be shown when the file could not be used.
    color_lut_changed: qt_signal!(ok: bool, error: QString),
    /// URL of the loaded LUT, for the project file. Empty when none is loaded.
    get_color_lut_url: qt_method!(fn(&self) -> QString),
    /// Describes the loaded LUT as JSON, or empty when none is loaded.
    ///
    /// JSON rather than a formatted sentence, like `get_external_audio_info`:
    /// the wording belongs in QML where `qsTr` can reach it.
    get_color_lut_info: qt_method!(fn(&self) -> QString),
    /// Readable path of the loaded LUT, for display.
    get_color_lut_path: qt_method!(fn(&self) -> QString),
    /// LUT strength, 0..1. Writing only updates a uniform - no re-upload.
    set_color_lut_amount: qt_method!(fn(&mut self, amount: f64)),
    get_color_lut_amount: qt_method!(fn(&self) -> f64),
    /// Lists the `.cube` files in a folder, as a JSON array of `{name, url}`.
    list_color_luts: qt_method!(fn(&self, folder_url: QString) -> QString),

    // ---- Color adjustments, applied after the LUT ----
    /// Sets one adjustment by name: exposure, contrast, saturation, temperature,
    /// tint, highlights, shadows or vignette.
    set_color_adjustment: qt_method!(fn(&mut self, name: QString, value: f64)),
    get_color_adjustment: qt_method!(fn(&self, name: QString) -> f64),
    /// Resets every adjustment to neutral.
    reset_color_adjustments: qt_method!(fn(&mut self)),

    set_offset: qt_method!(fn(&self, timestamp_us: i64, offset_ms: f64)),
    remove_offset: qt_method!(fn(&self, timestamp_us: i64)),
    clear_offsets: qt_method!(fn(&self)),
    offset_at_video_timestamp: qt_method!(fn(&self, timestamp_us: i64) -> f64),
    offsets_model: qt_property!(RefCell<SimpleListModel<OffsetItem>>; NOTIFY offsets_updated),
    offsets_updated: qt_signal!(),

    load_profiles: qt_method!(fn(&self, reload_from_disk: bool)),
    all_profiles_loaded: qt_signal!(),
    search_lens_profile_finished: qt_signal!(profiles: QVariantList),
    search_lens_profile: qt_method!(fn(&self, text: QString, favorites: QVariantList, aspect_ratio: i32, aspect_ratio_swapped: i32)),
    fetch_profiles_from_github: qt_method!(fn(&self)),
    lens_profiles_updated: qt_signal!(reload_from_disk: bool),

    set_sync_lpf: qt_method!(fn(&self, lpf: f64)),
    set_imu_lpf: qt_method!(fn(&self, lpf: f64)),
    set_imu_median_filter: qt_method!(fn(&self, size: i32)),
    set_gyrogate_filter: qt_method!(fn(&self, enabled: bool, strength: f64)),
    set_imu_rotation: qt_method!(fn(&self, pitch_deg: f64, roll_deg: f64, yaw_deg: f64)),
    set_acc_rotation: qt_method!(fn(&self, pitch_deg: f64, roll_deg: f64, yaw_deg: f64)),
    set_imu_orientation: qt_method!(fn(&self, orientation: String)),
    set_imu_bias: qt_method!(fn(&self, bx: f64, by: f64, bz: f64)),
    recompute_gyro: qt_method!(fn(&self)),

    analyze_optically: qt_method!(fn(&mut self)),
    set_optical_correction_enabled: qt_method!(fn(&self, enabled: bool)),
    clear_optical_correction: qt_method!(fn(&mut self)),
    set_ignore_file_motion: qt_method!(fn(&mut self, ignore: bool)),
    set_optical_correction_strength: qt_method!(fn(&mut self, strength: f64)),
    set_optical_correction_per_frame: qt_method!(fn(&mut self, per_frame: bool)),
    set_optical_tracking: qt_method!(fn(&mut self, method: String)),
    optical_correction_info: qt_method!(fn(&self) -> QString),
    optical_correction_changed: qt_signal!(),
    optical_tracked_points: qt_method!(fn(&self, timestamp_us: f64, stabilized: bool) -> QString),
    find_optical_tracks_in_rect: qt_method!(fn(&self, timestamp_us: f64, x0: f64, y0: f64, x1: f64, y1: f64, all_frames: bool, stabilized: bool) -> u32),
    cancel_optical_track_search: qt_method!(fn(&self)),
    optical_tracks_found: qt_signal!(search: u32, ids: QString),
    set_optical_points_overlay: qt_method!(fn(&self, shown: bool, selection: String, trail_frames: usize, max_trails: usize)),
    remove_optical_tracks: qt_method!(fn(&mut self, ids: String, remove: bool) -> QString),
    restore_optical_tracks: qt_method!(fn(&mut self)),
    optical_tracks_changed: qt_signal!(),

    override_video_fps: qt_method!(fn(&self, fps: f64, recompute: bool)),
    get_org_duration_ms: qt_method!(fn(&self) -> f64),
    get_scaled_duration_ms: qt_method!(fn(&self) -> f64),
    get_scaled_fps: qt_method!(fn(&self) -> f64),
    set_video_created_at: qt_method!(fn(&self, timestamp: u64)),

    recompute_threaded: qt_method!(fn(&mut self)),
    request_recompute: qt_signal!(),

    stab_enabled: qt_property!(bool; WRITE set_stab_enabled),
    show_detected_features: qt_property!(bool; WRITE set_show_detected_features),
    show_optical_flow: qt_property!(bool; WRITE set_show_optical_flow),
    fov: qt_property!(f64; WRITE set_fov),
    fov_overview: qt_property!(bool; WRITE set_fov_overview),
    show_safe_area: qt_property!(bool; WRITE set_show_safe_area),
    frame_readout_time: qt_property!(f64; WRITE set_frame_readout_time),
    frame_readout_direction: qt_property!(i32; WRITE set_frame_readout_direction),

    adaptive_zoom: qt_property!(f64; WRITE set_adaptive_zoom),
    fixed_zoom: qt_property!(bool; READ get_fixed_zoom WRITE set_fixed_zoom),
    zoom_limit_whole_clip: qt_property!(bool; READ get_zoom_limit_whole_clip WRITE set_zoom_limit_whole_clip),
    zooming_center_x: qt_property!(f64; WRITE set_zooming_center_x),
    zooming_center_y: qt_property!(f64; WRITE set_zooming_center_y),
    zooming_method: qt_property!(i32; WRITE set_zooming_method),

    focal_length_smoothing_enabled: qt_property!(bool; READ get_focal_length_smoothing_enabled WRITE set_focal_length_smoothing_enabled),
    focal_length_max_zoom_rate: qt_property!(f64; READ get_focal_length_max_zoom_rate WRITE set_focal_length_max_zoom_rate),
    lens_metadata_delay_frames: qt_property!(i32; READ get_lens_metadata_delay_frames WRITE set_lens_metadata_delay_frames NOTIFY lens_metadata_delay_changed),
    lens_metadata_delay_changed: qt_signal!(),
    has_lens_breathing: qt_property!(bool; READ has_lens_breathing NOTIFY gyro_changed),
    lens_breathing_enabled: qt_property!(bool; READ get_lens_breathing_enabled WRITE set_lens_breathing_enabled),

    additional_rotation_x: qt_property!(f64; WRITE set_additional_rotation_x),
    additional_rotation_y: qt_property!(f64; WRITE set_additional_rotation_y),
    additional_rotation_z: qt_property!(f64; WRITE set_additional_rotation_z),
    additional_translation_x: qt_property!(f64; WRITE set_additional_translation_x),
    additional_translation_y: qt_property!(f64; WRITE set_additional_translation_y),
    additional_translation_z: qt_property!(f64; WRITE set_additional_translation_z),

    lens_correction_amount: qt_property!(f64; WRITE set_lens_correction_amount),
    output_projection: qt_property!(i32; READ get_output_projection WRITE set_output_projection),
    frame_offset: qt_property!(i32; WRITE set_frame_offset),
    light_refraction_coefficient: qt_property!(f64; WRITE set_light_refraction_coefficient),
    set_video_speed: qt_method!(fn(&self, v: f64, s: bool, z: bool, zl: bool)),
    set_max_zoom: qt_method!(fn(&self, v: f64, iters: usize)),

    input_horizontal_stretch: qt_property!(f64; WRITE set_input_horizontal_stretch),
    input_vertical_stretch: qt_property!(f64; WRITE set_input_vertical_stretch),
    lens_is_asymmetrical: qt_property!(bool; WRITE set_lens_is_asymmetrical),

    background_mode: qt_property!(i32; WRITE set_background_mode),
    background_margin: qt_property!(f64; WRITE set_background_margin),
    background_margin_feather: qt_property!(f64; WRITE set_background_margin_feather),

    lens_loaded: qt_property!(bool; NOTIFY lens_changed),
    set_lens_param: qt_method!(fn(&self, param: QString, value: f64)),
    lens_changed: qt_signal!(),

    gyro_loaded: qt_property!(bool; NOTIFY gyro_changed),
    gyro_changed: qt_signal!(),

    has_gravity_vectors: qt_property!(bool; READ has_gravity_vectors NOTIFY gyro_changed),
    has_per_frame_focal_length: qt_property!(bool; READ has_per_frame_focal_length NOTIFY gyro_changed),
    has_varying_focal_length: qt_property!(bool; READ has_varying_focal_length NOTIFY gyro_changed),

    compute_progress: qt_signal!(id: u64, progress: f64),
    sync_progress: qt_signal!(progress: f64, ready: usize, total: usize),

    set_video_rotation: qt_method!(fn(&self, angle: f64)),

    set_trim_ranges: qt_method!(fn(&self, trim_ranges: QString)),

    set_output_size: qt_method!(fn(&self, width: usize, height: usize)),

    load_default_preset: qt_method!(fn(&mut self)),

    chart_data_changed: qt_signal!(),
    zooming_data_changed: qt_signal!(),
    keyframes_changed: qt_signal!(),

    cancel_current_operation: qt_method!(fn(&mut self)),

    sync_in_progress: qt_property!(bool; NOTIFY sync_in_progress_changed),
    sync_in_progress_changed: qt_signal!(),

    calib_in_progress: qt_property!(bool; NOTIFY calib_in_progress_changed),
    calib_in_progress_changed: qt_signal!(),
    calib_progress: qt_signal!(progress: f64, rms: f64, ready: usize, total: usize, good: usize, sharpness: f64),
    /// `calibration::CalibrationMethod` and `CalibrationModel` as `i32`, which `init_calibrator` puts into the calibrator.
    /// Every file gets a new controller, so QML sets them again for each one (`applyCalibrationChoice`)
    calibration_method: qt_property!(i32; WRITE set_calibration_method),
    calibration_model: qt_property!(i32; WRITE set_calibration_model),

    loading_gyro_in_progress: qt_property!(bool; NOTIFY loading_gyro_in_progress_changed),
    loading_gyro_in_progress_changed: qt_signal!(),
    loading_gyro_progress: qt_signal!(progress: f64),

    calib_model: qt_property!(RefCell<SimpleListModel<CalibrationItem>>; NOTIFY calib_model_updated),
    calib_model_updated: qt_signal!(),

    add_calibration_point: qt_method!(fn(&mut self, timestamp_us: i64, no_marker: bool)),
    remove_calibration_point: qt_method!(fn(&mut self, timestamp_us: i64)),

    quats_at_timestamp: qt_method!(fn(&self, timestamp_us: i64) -> QVariantList),
    mesh_at_frame: qt_method!(fn(&self, frame: usize) -> QVariantList),
    get_scaling_ratio: qt_method!(fn(&self) -> f64),
    get_min_fov: qt_method!(fn(&self) -> f64),
    get_manual_zoom_missed: qt_method!(fn(&self) -> f64),

    init_calibrator: qt_method!(fn(&mut self)),

    get_urls_from_gyroflow_file: qt_method!(fn(&mut self, url: QUrl) -> QStringList),
    get_version_from_gyroflow_file: qt_method!(fn(&mut self, url: QUrl) -> u32),
    import_gyroflow_file: qt_method!(fn(&mut self, url: QUrl)),
    import_gyroflow_data: qt_method!(fn(&mut self, data: QString)),
    gyroflow_file_loaded: qt_signal!(obj: QJsonObject),
    export_gyroflow_file: qt_method!(fn(&self, url: QUrl, typ: QString, additional_data: QJsonObject)),
    export_gyroflow_data: qt_method!(fn(&self, typ: QString, additional_data: QJsonObject) -> QString),

    input_file_url: qt_property!(QString; READ get_input_file_url NOTIFY input_file_url_changed),
    input_file_url_changed: qt_signal!(),

    project_file_url: qt_property!(QString; READ get_project_file_url NOTIFY project_file_url_changed),
    project_file_url_changed: qt_signal!(),

    check_updates: qt_method!(fn(&self)),
    updates_available: qt_signal!(version: QString, changelog: QString),
    check_server_message: qt_method!(fn(&self)),
    server_message: qt_signal!(json: QString),
    rate_profile: qt_method!(fn(&self, name: QString, json: QString, checksum: QString, is_good: bool)),
    request_profile_ratings: qt_method!(fn(&self)),

    set_preview_pipeline: qt_method!(fn(&self, index: i32)),
    set_gpu_decoding: qt_method!(fn(&self, enabled: bool)),

    list_gpu_devices: qt_method!(fn(&self)),
    set_device: qt_method!(fn(&self, i: i32)),
    set_rendering_gpu_type_from_name: qt_method!(fn(&self, name: String)),
    gpu_list_loaded: qt_signal!(list: QJsonArray),

    set_digital_lens_name: qt_method!(fn(&self, name: String)),
    set_digital_lens_param: qt_method!(fn(&self, index: usize, value: f64)),

    get_username: qt_method!(fn(&self) -> QString),
    copy_to_clipboard: qt_method!(fn(&self, text: QString)),

    image_to_b64: qt_method!(fn(&self, img: QImage) -> QString),
    export_preset: qt_method!(fn(&self, url: QUrl, data: QJsonObject, save_type: QString, preset_name: QString) -> QString),
    export_full_metadata: qt_method!(fn(&self, url: QUrl, gyro_url: QUrl)),
    export_parsed_metadata: qt_method!(fn(&self, url: QUrl)),
    export_gyro_data: qt_method!(fn(&self, url: QUrl, data: QJsonObject)),

    message: qt_signal!(text: QString, arg: QString, callback: QString, id: QString),
    error: qt_signal!(text: QString, arg: QString, callback: QString),

    request_location: qt_signal!(url: QString, typ: QString),

    set_keyframe: qt_method!(fn(&self, typ: String, timestamp_us: i64, value: f64)),
    set_keyframe_easing: qt_method!(fn(&self, typ: String, timestamp_us: i64, easing: String)),
    keyframe_easing: qt_method!(fn(&self, typ: String, timestamp_us: i64) -> String),
    set_keyframe_timestamp: qt_method!(fn(&self, typ: String, id: u32, timestamp_us: i64)),
    keyframe_id: qt_method!(fn(&self, typ: String, timestamp_us: i64) -> u32),
    remove_keyframe: qt_method!(fn(&self, typ: String, timestamp_us: i64)),
    clear_keyframes_type: qt_method!(fn(&self, typ: String)),
    keyframe_value_at_video_timestamp: qt_method!(fn(&self, typ: String, timestamp_ms: f64) -> QJSValue),
    is_keyframed: qt_method!(fn(&self, typ: String) -> bool),
    set_prevent_recompute: qt_method!(fn(&self, v: bool)),

    keyframe_value_updated: qt_signal!(keyframe: String, value: f64),
    update_keyframe_values: qt_method!(fn(&self, timestamp_ms: f64)),

    check_external_sdk: qt_method!(fn(&self, filename: QString) -> bool),
    install_external_sdk: qt_method!(fn(&self, url: QString)),
    external_sdk_progress: qt_signal!(percent: f64, sdk_name: QString, error_string: QString, url: QString),

    mp4_merge: qt_method!(fn(&self, file_list: QStringList, output_folder: QUrl, output_filename: QString)),
    mp4_merge_progress: qt_signal!(percent: f64, error_string: QString, url: QString),

    save_gyrogate_copy: qt_method!(fn(&self, strength: f64)),
    gyrogate_copy_progress: qt_signal!(percent: f64, error_string: QString, url: QString, report: QString),

    is_nle_installed: qt_method!(fn(&self) -> bool),
    nle_plugins: qt_method!(fn(&self, command: QString, typ: QString) -> QString),
    nle_plugins_result: qt_signal!(command: QString, result: QString),

    has_per_frame_lens_data: qt_method!(fn(&self) -> bool),
    has_ai_optical_flow: qt_method!(fn(&self) -> bool),
    export_stmap: qt_method!(fn(&self, folder_url: QUrl, per_frame: bool)),
    stmap_progress: qt_signal!(progress: f64, ready: usize, total: usize),

    // ---------- REDline conversion ----------
    find_redline: qt_method!(fn(&self) -> QString),
    // ---------- REDline conversion ----------

    play_sound: qt_method!(fn(&mut self, typ: String)),
    data_folder: qt_method!(fn(&self) -> QUrl),

    image_sequence_start: qt_property!(i32),
    image_sequence_fps: qt_property!(f64),
    image_sequence_frame_rate: qt_method!(fn(&self, url: QUrl) -> f64),
    output_overwrites_input: qt_method!(fn(&self, folder: QUrl, filename: QString, codec: QString) -> QString),

    preview_resolution: i32,
    processing_resolution: i32,

    current_fov: qt_property!(f64; NOTIFY processing_info_changed),
    current_minimal_fov: qt_property!(f64; NOTIFY processing_info_changed),
    current_focal_length: qt_property!(f64; NOTIFY processing_info_changed),
    processing_info: qt_property!(QString; NOTIFY processing_info_changed),
    processing_info_changed: qt_signal!(),

    cancel_flag: Arc<AtomicBool>,
    // Loading telemetry has its own: the other operations reset the shared one when they start, and a load has to stay
    // cancelled once a newer one replaced it. Results of a replaced load are dropped, see `begin_telemetry_load`
    telemetry_cancel_flag: Arc<AtomicBool>,
    telemetry_load_id: Arc<AtomicUsize>,
    // Telemetry loads clear and write the motion data and lens of the stabilizer, so they run one after another
    telemetry_queue: util::SerialQueue,
    preview_pipeline: Arc<AtomicUsize>,

    ongoing_computations: BTreeSet<u64>,
    optical_analysis_running: bool,
    /// The last of `find_optical_tracks_in_rect`'s searches: the ones before it stop
    optical_track_search: Arc<AtomicU32>,
    /// `remeasure_optical_correction`s running
    optical_remeasures: usize,

    /// External audio track imported by the user.
    ///
    /// It lives in the controller and not in the `StabilizationManager` because
    /// stabilization never needs it - only the waveform lane and the export do.
    pub external_audio: Option<fpvflow_core::audio::AudioTrack>,
    /// Offset the preview file on disk was written with, to skip rewriting it
    /// when nothing changed since the last playback.
    external_audio_preview_offset: Option<f64>,

    /// The unofficial profile `load_focal_length_profile` replaced, for `restore_lens_profile`
    replaced_lens_profile: Option<core::lens_profile::LensProfile>,

    pub stabilizer: Arc<StabilizationManager>,
}

impl Controller {
    pub fn new() -> Self {
        Self {
            preview_resolution: -1,
            processing_resolution: 720,
            ..Default::default()
        }
    }

    fn load_video(&mut self, url: QUrl, player: QJSValue) {
        self.stabilizer.clear();
        // The lens stays for the next file, but the profile a generated one replaced was the previous file's
        self.replaced_lens_profile = None;
        let url = util::qurl_to_encoded(url.clone());
        let filename = filesystem::get_filename(&url);

        // Load current (clean) state to the UI
        if self.stabilizer.lens_calibrator.read().is_none() {
            if let Ok(current_state) = self.stabilizer.export_gyroflow_data(core::GyroflowProjectType::Simple, "{}", None) {
                if let Ok(current_state) = serde_json::from_str(current_state.as_str()) as serde_json::Result<serde_json::Value> {
                    self.gyroflow_file_loaded(util::serde_json_to_qt_object(&current_state));
                }
            }
        }

        self.chart_data_changed();
        self.keyframes_changed();
        self.update_offset_model();

        *self.stabilizer.input_file.write() = fpvflow_core::InputFile {
            url: url.clone(),
            project_file_url: None,
            image_sequence_start: self.image_sequence_start,
            image_sequence_fps: self.image_sequence_fps,
            preset_name: None,
            preset_output_size: None,
        };
        self.input_file_url_changed();
        self.project_file_url_changed();

        let mut custom_decoder = String::new(); // eg. BRAW:format=rgba64le
        if self.image_sequence_start > 0 {
            custom_decoder = format!("FFmpeg:avformat_options=start_number={}", self.image_sequence_start);
        }

        let options = {
            let target_height = self.preview_resolution;
            if target_height > 0 {
                format!(":scale={}x{}", (target_height * 16) / 9, target_height)
            } else {
                "".to_owned()
            }
        };

        if filename.to_ascii_lowercase().ends_with("braw") {
            let gpu = if self.stabilizer.gpu_decoding.load(SeqCst) { "auto" } else { "no" }; // Disable GPU decoding for BRAW
            custom_decoder = format!("BRAW:gpu={}{}", gpu, options);
        }
        if filename.to_ascii_lowercase().ends_with("r3d") || filename.to_ascii_lowercase().ends_with("nev") {
            custom_decoder = format!("R3D:gpu=auto{}", options);
        }
        if filename.to_ascii_lowercase().ends_with("crm") {
            custom_decoder = format!("CRM:gpu=auto{}", options); // The Canon SDK develops on the GPU only
        }
        if !custom_decoder.is_empty() {
            ::log::debug!("Custom decoder: {custom_decoder}");
        }

        if let Some(vid) = player.to_qobject::<MDKVideoItem>() {
            let vid = unsafe { &mut *vid.as_ptr() }; // vid.borrow_mut()
            filesystem::stop_accessing_url(&util::qurl_to_encoded(vid.url.clone()), false);
            filesystem::start_accessing_url(&url, false);
            vid.setUrl(QUrl::from(QString::from(url)), QString::from(custom_decoder));
        }
    }

    fn get_input_file_url(&self) -> QString {
        QString::from(self.stabilizer.input_file.read().url.clone())
    }
    fn get_project_file_url(&self) -> QString {
        QString::from(self.stabilizer.input_file.read().project_file_url.as_ref().cloned().unwrap_or_default())
    }

    fn start_autosync(&mut self, timestamps_fract: String, sync_params: String, mode: String) {
        if mode == "synchronize" && !self.stabilizer.gyro.read().has_motion() {
            // Nothing to synchronize: the motion comes from the video itself, and the optical analysis measures it
            // (per row, parallax aside) far better than the pose estimation of the sync points did
            return self.analyze_optically();
        }
        rendering::clear_log();

        let sync_params = serde_json::from_str(&sync_params) as serde_json::Result<synchronization::SyncParams>;
        if let Err(e) = sync_params {
            self.sync_in_progress = false;
            self.sync_in_progress_changed();
            return self.error(QString::from("An error occurred: %1"), QString::from(format!("JSON parse error: {}", e)), QString::default());
        }
        let mut sync_params = sync_params.unwrap();

        sync_params.initial_offset     *= 1000.0; // s to ms
        sync_params.time_per_syncpoint *= 1000.0; // s to ms
        sync_params.search_size        *= 1000.0; // s to ms
        sync_params.every_nth_frame     = sync_params.every_nth_frame.max(1);

        let for_rs = mode == "estimate_rolling_shutter";

        self.sync_in_progress = true;
        self.sync_in_progress_changed();

        let timestamps_fract: Vec<f64> = timestamps_fract.split(';').filter_map(|x| x.parse::<f64>().ok()).collect();

        let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (percent, ready, total): (f64, usize, usize)| {
            this.sync_in_progress = ready < total || percent < 1.0;
            this.sync_in_progress_changed();
            this.chart_data_changed();
            this.sync_progress(percent, ready, total);
        });
        let set_offsets = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, offsets: Vec<(f64, f64, f64)>| {
            if for_rs {
                if let Some(offs) = offsets.first() {
                    this.rolling_shutter_estimated(offs.1);
                }
            } else {
                let mut gyro = this.stabilizer.gyro.write();
                gyro.prevent_recompute = true;
                for x in offsets {
                    ::log::info!("Setting offset at {:.4}: {:.4} (cost {:.4})", x.0, x.1, x.2);
                    let new_ts = ((x.0 - x.1) * 1000.0) as i64;
                    { // Check the offset
                        let sync_data = this.stabilizer.sync_data.read();
                        if !sync_data.rank.is_empty() {
                            let index = ((x.0 - x.1) as f64 / (sync_data.ratio * 1000.0)).round() as usize;
                            if index < sync_data.rank.len() && sync_data.rank[index] < 13.0 {
                                continue;
                            }
                        }
                    }
                    // Remove existing offsets within 100ms range
                    gyro.remove_offsets_near(new_ts, 100.0);
                    gyro.set_offset(new_ts, x.1);
                }
                gyro.prevent_recompute = false;
                gyro.adjust_offsets();
                this.stabilizer.keyframes.write().update_gyro(&gyro);
                this.stabilizer.invalidate_zooming();
            }
            this.update_offset_model();
            this.request_recompute();
        });
        let set_orientation = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, orientation: String| {
            ::log::info!("Setting orientation {}", &orientation);
            this.orientation_guessed(QString::from(orientation));
        });
        let set_lens_delay = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, estimate: Option<(i32, f64, f64)>| {
            if let Some((delay_frames, exact, correlation)) = estimate {
                ::log::info!("Lens metadata delay estimated at {delay_frames} frames ({exact:.2} exact, correlation {correlation:.2})");
                this.stabilizer.params.write().lens_metadata_delay_frames = delay_frames;
                this.lens_metadata_delay_changed();
                this.lens_delay_estimated(delay_frames, correlation);
            } else {
                ::log::warn!("Lens metadata delay could not be estimated");
                this.lens_delay_estimated(0, 0.0);
            }
            this.sync_in_progress = false;
            this.sync_in_progress_changed();
            this.request_recompute();
        });
        let err = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (msg, mut arg): (String, String)| {
            arg.push_str("\n\n");
            arg.push_str(&rendering::get_log());

            this.error(QString::from(msg), QString::from(arg), QString::default());

            this.sync_in_progress = false;
            this.sync_in_progress_changed();
            this.update_offset_model();
            this.request_recompute();
        });
        self.sync_progress(0.0, 0, 0);

        self.cancel_flag.store(false, SeqCst);

        let stabilizer = self.stabilizer.clone();
        let cancel_flag = self.cancel_flag.clone();
        let input_file = self.stabilizer.input_file.read().clone();
        let proc_height = self.processing_resolution;
        let gpu_decoding = self.stabilizer.gpu_decoding.load(SeqCst);
        // The process is set up in the worker: picking the frames for the lens delay extracts the focal length
        // curve of the whole clip
        core::run_threaded(move || {
            let mut sync = match AutosyncProcess::from_manager(&stabilizer, &timestamps_fract, sync_params, mode, cancel_flag.clone()) {
                Ok(sync) => sync,
                // No zoom to measure on: the same outcome as an analysis that found none, with its own message
                Err(AutosyncError::NoZoomInMetadata) => return set_lens_delay(None),
                Err(AutosyncError::InvalidParameters) => return err(("An error occurred: %1".to_string(), "Invalid parameters".to_string())),
            };
            sync.on_progress(move |percent, ready, total| {
                progress((percent, ready, total));
            });
            sync.on_finished(move |arg| {
                match arg {
                    AutosyncResult::Offsets(offsets) => set_offsets(offsets),
                    AutosyncResult::Orientation(Some(orientation)) => set_orientation(orientation.0),
                    AutosyncResult::LensDelay(estimate) => set_lens_delay(estimate.map(|e| (e.delay_frames, e.delay_frames_exact, e.correlation))),
                    _ => ()
                };
            });

            let ranges = sync.get_ranges();
            // Every frame where the process needs consecutive ones (the optical analysis, the lens delay estimate), once
            // it knows it can run
            let every_nth_frame = sync.every_nth_frame();
            let mut frame_no = 0;
            let mut abs_frame_no = 0;

            let mut decoder_options = ffmpeg_next::Dictionary::new();
            if input_file.image_sequence_fps > 0.0 {
                let fps = rendering::fps_to_rational(input_file.image_sequence_fps);
                decoder_options.set("framerate", &format!("{}/{}", fps.numerator(), fps.denominator()));
            }
            if input_file.image_sequence_start > 0 {
                decoder_options.set("start_number", &format!("{}", input_file.image_sequence_start));
            }
            if proc_height > 0 {
                decoder_options.set("scale", &format!("{}x{}", (proc_height * 16) / 9, proc_height));
            }
            ::log::debug!("Decoder options: {:?}", decoder_options);

            let sync = std::rc::Rc::new(sync);

            match VideoProcessor::from_file(&input_file.url, gpu_decoding, 0, Some(decoder_options)) {
                Ok(mut proc) => {
                    let err2 = err.clone();
                    let sync2 = sync.clone();
                    proc.on_frame(move |timestamp_us, input_frame, _output_frame, converter, _rate_control| {
                        assert!(_output_frame.is_none());

                        if abs_frame_no % every_nth_frame == 0 {
                            let h = if proc_height > 0 { proc_height as u32 } else { input_frame.height() };
                            let ratio = input_frame.height() as f64 / h as f64;
                            let sw = (input_frame.width() as f64 / ratio).round() as u32;
                            let sh = (input_frame.height() as f64 / (input_frame.width() as f64 / sw as f64)).round() as u32;
                            match converter.scale(input_frame, ffmpeg_next::format::Pixel::GRAY8, sw, sh) {
                                Ok(small_frame) => {
                                    let (width, height, stride, pixels) = (small_frame.plane_width(0), small_frame.plane_height(0), small_frame.stride(0), small_frame.data(0));

                                    sync2.feed_frame(timestamp_us, frame_no, width, height, stride, pixels);
                                },
                                Err(e) => {
                                    err2(("An error occurred: %1".to_string(), e.to_string()))
                                }
                            }
                            frame_no += 1;
                        }
                        abs_frame_no += 1;
                        Ok(())
                    });
                    if let Err(e) = proc.start_decoder_only(ranges, cancel_flag.clone()) {
                        err(("An error occurred: %1".to_string(), e.to_string()));
                    }
                    sync.finished_feeding_frames();
                }
                Err(error) => {
                    err(("An error occurred: %1".to_string(), error.to_string()));
                }
            };
        });
    }

    /// "Analyze image optically": tracks every frame of the trim ranges (the whole clip without any) and measures the
    /// correction of the motion data, see `synchronization::optical_motion`. Reports progress like the synchronization does
    fn analyze_optically(&mut self) {
        // One at a time: Auto sync on a file without motion data comes here too, and the timeline can start it while
        // an analysis runs
        if self.optical_analysis_running { return; }
        self.optical_analysis_running = true;
        rendering::clear_log();

        self.sync_in_progress = true;
        self.sync_in_progress_changed();
        self.sync_progress(0.0, 0, 0);
        self.cancel_flag.store(false, SeqCst);

        let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (percent, ready, total): (f64, usize, usize)| {
            this.sync_progress(percent, ready, total);
        });
        let finished = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, result: Result<(), String>| {
            this.optical_analysis_running = false;
            this.sync_in_progress = false;
            this.sync_in_progress_changed();
            this.sync_progress(1.0, 0, 0);
            match result {
                Ok(()) => {
                    this.stabilizer.invalidate_zooming();
                    this.request_recompute();
                    this.chart_data_changed();
                },
                Err(e) if e == "Cancelled" => { },
                Err(e) => {
                    let mut arg = e;
                    arg.push_str("\n\n");
                    arg.push_str(&rendering::get_log());
                    this.error(QString::from("An error occurred: %1"), QString::from(arg), QString::default());
                }
            }
            this.optical_correction_changed();
            this.optical_tracks_changed();
        });

        let stabilizer = self.stabilizer.clone();
        let cancel_flag = self.cancel_flag.clone();
        core::run_threaded(move || {
            // Fitted with the strength set here too, so a long clip's fit doesn't hold up the UI
            finished(rendering::analyze_optically(&stabilizer, cancel_flag, None, move |percent, ready, total| progress((percent, ready, total))));
        });
    }

    fn estimate_bias(&mut self, timestamps_fract: QString) {
        let timestamps_fract: Vec<f64> = timestamps_fract.to_string().split(';').filter_map(|x| x.parse::<f64>().ok()).collect();

        let org_duration_ms = self.stabilizer.params.read().duration_ms;

        // sample 400 ms
        let ranges_ms: Vec<(f64, f64)> = timestamps_fract.iter().map(|x| {
            let range = (
                ((x * org_duration_ms) - (200.0)).max(0.0),
                ((x * org_duration_ms) + (200.0)).min(org_duration_ms)
            );
            (range.0, range.1)
        }).collect();

        if !ranges_ms.is_empty() {
            let bias = self.stabilizer.gyro.read().find_bias(ranges_ms[0].0, ranges_ms[0].1);
            self.bias_estimated(bias.0, bias.1, bias.2);
        }
    }

    fn get_optimal_sync_points(&mut self, target_sync_points: usize, initial_offset: f64) -> QString {
        QString::from(self.stabilizer.get_optimal_sync_points(target_sync_points, initial_offset * 1000.0).into_iter().map(|x| x.to_string()).join(";"))
    }

    fn update_chart(&mut self, chart: QJSValue, series: String) -> bool {
        // Only update the chart if we're finished recomputing
        if !self.ongoing_computations.is_empty() {
            return false;
        }
        if let Some(chart) = chart.to_qobject::<TimelineGyroChart>() {
            let chart = unsafe { &mut *chart.as_ptr() }; // _self.borrow_mut();

            if self.stabilizer.pose_estimator.estimated_gyro.is_locked() ||
               self.stabilizer.pose_estimator.estimated_quats.is_locked() ||
               self.stabilizer.gyro.is_locked() ||
               self.stabilizer.params.is_locked() {
                ::log::debug!("Chart mutex locked, retrying");
                return false;
            }

            if series.is_empty() {
                if let Some(est_gyro) = self.stabilizer.pose_estimator.estimated_gyro.try_read() {
                    chart.setSyncResults(&est_gyro);
                    if let Some(est_quats) = self.stabilizer.pose_estimator.estimated_quats.try_read() {
                        chart.setSyncResultsQuats(&est_quats);
                    }
                }
            }

            if let Some(gyro) = self.stabilizer.gyro.try_read() {
                if let Some(params) = self.stabilizer.params.try_read() {
                    if let Some(keyframes) = self.stabilizer.keyframes.try_read() {
                        chart.setFromGyroSource(&gyro, &params, &keyframes, &series);
                        return true;
                    }
                }
            }
        }
        false
    }

    fn update_frequency_graph(&mut self, graph: QJSValue, idx: usize, ts: f64, sr: f64, fft_size: usize) {
        if let Some(graph) = graph.to_qobject::<FrequencyGraph>() {
            let graph = unsafe { &mut *graph.as_ptr() }; // _self.borrow_mut();

            let gyro = &self.stabilizer.gyro.read();
            let file_metadata = gyro.file_metadata.read();
            let raw_imu = gyro.raw_imu(&file_metadata);

            if !raw_imu.is_empty() {
                let dt_ms = 1000.0 / sr;
                let center_ts = ts - gyro.offset_at_video_timestamp(ts);
                let last_ts  = center_ts + dt_ms * (fft_size as f64)/2.0;
                let mut sample_ts = last_ts.min(raw_imu.last().unwrap().timestamp_ms) - (fft_size as f64) * dt_ms;
                sample_ts = sample_ts.max(0.0);

                let mut prev_ts = 0.0;
                let mut prev_val = 0.0;

                let mut samples: Vec<f64> = Vec::with_capacity(fft_size);
                for x in raw_imu {
                    let mut val = 0.0;
                    if idx < 3 {
                        if let Some(g) = x.gyro.as_ref() {
                            val = g[idx % 3];
                        }
                    } else {
                        if let Some(g) = x.accl.as_ref() {
                            val = g[idx % 3];
                        }
                    }

                    while x.timestamp_ms > sample_ts && samples.len() < fft_size {
                        let frac = (sample_ts - prev_ts) / (x.timestamp_ms - prev_ts);
                        let interpolated = prev_val + (val - prev_val) * frac.clamp(0.0, 1.0);
                        samples.push(interpolated /*+ samples.last().unwrap_or(&0.0)*/);
                        sample_ts += dt_ms;
                    }

                    if samples.len() >= fft_size {
                        break;
                    }

                    prev_ts = x.timestamp_ms;
                    prev_val = val;
                }

                if samples.len() == fft_size {
                    graph.setData(&samples, sr);
                } else {
                    graph.setData(&[], 0.0);
                }
            }
        }
    }

    fn update_keyframes_view(&mut self, view: QJSValue) {
        if let Some(view) = view.to_qobject::<TimelineKeyframesView>() {
            let view = unsafe { &mut *view.as_ptr() }; // _self.borrow_mut();

            view.setKeyframes(&self.stabilizer.keyframes.read());
        }
    }

    fn update_offset_model(&mut self) {
        self.offsets_model = RefCell::new(self.stabilizer.gyro.read().get_offsets_plus_linear().iter().map(|(k, v)| OffsetItem {
            timestamp_us: *k,
            offset_ms: v.0,
            linear_offset_ms: v.1
        }).collect());

        util::qt_queued_callback(QPointer::from(self as &Self), |this, _| {
            this.offsets_updated();
            this.chart_data_changed();
        })(());
    }

    fn video_file_loaded(&mut self, player: QJSValue) {
        let stab = self.stabilizer.clone();

        if let Some(vid) = player.to_qobject::<MDKVideoItem>() {
            let vid = unsafe { &mut *vid.as_ptr() }; // vid.borrow_mut()
            let duration_ms = vid.duration;
            let fps = vid.frameRate;
            let frame_count = vid.frameCount as usize;
            let video_size = (vid.videoWidth as usize, vid.videoHeight as usize);

            self.set_preview_resolution(self.preview_resolution, player);

            if duration_ms > 0.0 && fps > 0.0 {
                stab.init_from_video_data(duration_ms, fps, frame_count, video_size);
                stab.set_output_size(video_size.0, video_size.1);
            }
        }
    }

    fn load_telemetry(&mut self, url: QUrl, is_main_video: bool, player: QJSValue, sample_index: i32, project_version: u32) {
        let url = util::qurl_to_encoded(url);
        let stab = self.stabilizer.clone();
        let filename = filesystem::get_filename(&url);
        let mut load_options = fpvflow_core::gyro_source::FileLoadOptions::default();
        load_options.project_version = project_version as _;

        if let Some(vid) = player.to_qobject::<MDKVideoItem>() {
            let vid = unsafe { &mut *vid.as_ptr() }; // vid.borrow_mut()
            let duration_ms = vid.duration;
            let fps = vid.frameRate;
            let frame_count = vid.frameCount as usize;
            let video_size = (vid.videoWidth as usize, vid.videoHeight as usize);
            let (load_id, cancel_flag) = self.begin_telemetry_load();
            let current_load_id = self.telemetry_load_id.clone();
            // A project import this load replaced can't reset it anymore (its results are dropped), and nothing else is loading now
            self.stabilizer.prevent_recompute.store(false, SeqCst);

            if is_main_video {
                self.set_preview_resolution(self.preview_resolution, player);
            }

            let err = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, (msg, arg): (String, String)| {
                if this.telemetry_load_id.load(SeqCst) != load_id { return; }
                this.error(QString::from(msg), QString::from(arg), QString::default());
            });

            let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, progress: f64| {
                if this.telemetry_load_id.load(SeqCst) != load_id { return; }
                this.loading_gyro_in_progress = progress < 1.0;
                this.loading_gyro_progress(progress);
                this.loading_gyro_in_progress_changed();
            });
            let stab2 = stab.clone();
            let finished = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, params: (bool, QString, QString, bool, serde_json::Value)| {
                if this.telemetry_load_id.load(SeqCst) != load_id { return; }
                this.gyro_loaded = params.3; // Contains motion
                this.gyro_changed();

                this.loading_gyro_in_progress = false;
                this.loading_gyro_progress(1.0);
                this.loading_gyro_in_progress_changed();

                this.update_offset_model();
                this.chart_data_changed();

                this.telemetry_loaded(params.0, params.1, params.2, util::serde_json_to_qt_object(&params.4));

                stab2.invalidate_ongoing_computations();
                stab2.invalidate_smoothing();
                this.request_recompute();
            });
            let load_lens = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, path: String| {
                if this.telemetry_load_id.load(SeqCst) != load_id { return; }
                this.load_lens_profile(path.into());
            });
            let reload_lens = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, _| {
                if this.telemetry_load_id.load(SeqCst) != load_id { return; }
                let lens = this.stabilizer.lens.read();
                if this.lens_loaded || !lens.path_to_file.is_empty() {
                    this.lens_loaded = true;
                    this.lens_changed();
                    let json = lens.get_json().unwrap_or_default();
                    this.lens_profile_loaded(QString::from(json), QString::from(lens.path_to_file.as_str()), QString::from(lens.checksum.clone().unwrap_or_default()));
                }
            });

            if duration_ms > 0.0 && fps > 0.0 {
                if is_main_video {
                    stab.init_from_video_data(duration_ms, fps, frame_count, video_size);
                    stab.set_output_size(video_size.0, video_size.1);
                }

                self.loading_gyro_in_progress = true;
                self.loading_gyro_in_progress_changed();
                self.telemetry_queue.run(move || {
                    // Replaced by a newer load while it waited for the previous one
                    if current_load_id.load(SeqCst) != load_id { return; }
                    let load_cancel_flag = cancel_flag.clone();

                    let mut additional_data = serde_json::Value::Object(serde_json::Map::new());
                    let additional_obj = additional_data.as_object_mut().unwrap();

                    {
                        if let Ok(mut file) = filesystem::open_file(&url, false, false) {
                            let filesize = file.size;
                            if is_main_video {
                                // Ignore the error here, video file may not contain the telemetry and it's ok
                                let _ = stab.load_gyro_data(file.get_file(), filesize, &url, is_main_video, &load_options, progress, cancel_flag);

                                stab.recompute_undistortion();
                            } else {
                                if sample_index > -1 {
                                    load_options.sample_index = Some(sample_index as usize);
                                }

                                if let Err(e) = stab.load_gyro_data(file.get_file(), filesize, &url, is_main_video, &load_options, progress, cancel_flag) {
                                    err(("An error occurred: %1".to_string(), e.to_string()));
                                }
                            }
                        }
                    }

                    if current_load_id.load(SeqCst) != load_id { return; }

                    stab.recompute_smoothness();

                    let gyro = stab.gyro.read();
                    let file_metadata = gyro.file_metadata.read();
                    let detected = file_metadata.detected_source.as_ref().map(String::clone).unwrap_or_default();
                    let has_raw_gyro = !file_metadata.raw_imu.is_empty();
                    let has_quats = !file_metadata.quaternions.is_empty();
                    let has_motion = has_raw_gyro || has_quats;
                    // Cancelled, it didn't load anything: the UI must not take the file as loaded and skip loading it again
                    additional_obj.insert("cancelled".to_owned(),         serde_json::Value::Bool(load_cancel_flag.load(SeqCst)));
                    additional_obj.insert("imu_orientation".to_owned(),   serde_json::Value::String(gyro.imu_transforms.imu_orientation.clone().unwrap_or_else(|| "XYZ".into())));
                    additional_obj.insert("contains_raw_gyro".to_owned(), serde_json::Value::Bool(has_raw_gyro));
                    additional_obj.insert("contains_quats".to_owned(),    serde_json::Value::Bool(has_quats));
                    additional_obj.insert("contains_motion".to_owned(),   serde_json::Value::Bool(has_motion));
                    additional_obj.insert("has_accurate_timestamps".to_owned(), serde_json::Value::Bool(file_metadata.has_accurate_timestamps));
                    additional_obj.insert("contains_focus_distance".to_owned(), serde_json::Value::Bool(
                        file_metadata.lens_params.values().any(|x| x.focus_distance.is_some())
                    ));
                    additional_obj.insert("contains_iris".to_owned(), serde_json::Value::Bool(
                        file_metadata.lens_params.values().any(|x| x.iris_fstop.is_some() || x.iris_tstop.is_some())
                    ));
                    additional_obj.insert("sample_rate".to_owned(),       serde_json::to_value(fpvflow_core::gyro_source::GyroSource::get_sample_rate(&*file_metadata)).unwrap());
                    // DJI O4 units with the ICM-40609-D gyro record false rotations: say which
                    // gyro the unit likely has and how many false bursts the clip carries.
                    if let Some(unit) = fpvflow_core::gyrogate::unit::classify(&file_metadata.additional_data) {
                        let summary = fpvflow_core::gyrogate::memory::analyze(&file_metadata.quaternions, &Default::default());
                        additional_obj.insert("gyrogate".to_owned(), serde_json::json!({
                            "unit": unit,
                            "summary": summary,
                            "repaired_copy": std::path::Path::new(&filesystem::get_filename(&gyro.file_url)).file_stem()
                                .is_some_and(|stem| stem.to_string_lossy().ends_with(fpvflow_core::gyrogate::COPY_SUFFIX)),
                        }));
                    }
                    let has_builtin_profile = file_metadata.lens_profile.as_ref().map(|y| y.is_object()).unwrap_or_default();
                    let md_data = file_metadata.additional_data.clone();
                    // The rate the motion data was captured at, where the video presents its frames at another one, as the
                    // load decided it (`StabilizationManager::capture_frame_rate`)
                    if let Some(md_fps) = gyro.capture_frame_rate {
                        additional_obj.insert("realtime_fps".to_owned(), serde_json::Number::from_f64(md_fps).unwrap().into());
                    }
                    drop(file_metadata);
                    drop(gyro);

                    let camera_id = stab.camera_id.read();

                    let id_str = camera_id.as_ref().map(|v| v.get_identifier_for_autoload()).unwrap_or_default();
                    if is_main_video && !id_str.is_empty() && !has_builtin_profile {
                        let mut db = stab.lens_profile_db.write();
                        db.on_loaded(move |db| {
                            if db.contains_id(&id_str) {
                                load_lens(id_str);
                            }
                        });
                    }
                    if is_main_video {
                        reload_lens(());
                    }

                    if let Some(cam_id) = camera_id.as_ref() {
                        additional_obj.insert("camera_identifier".to_owned(), serde_json::to_value(cam_id).unwrap());
                    }
                    drop(camera_id);

                    if md_data.is_object() {
                        fpvflow_core::util::merge_json(&mut additional_data, &md_data);
                    }

                    additional_data.as_object_mut().unwrap().insert("frame_readout_time".to_owned(), serde_json::to_value(stab.params.read().frame_readout_time.abs()).unwrap());
                    additional_data.as_object_mut().unwrap().insert("frame_readout_direction".to_owned(), serde_json::to_value(stab.params.read().frame_readout_direction).unwrap());

                    finished((is_main_video, filename.into(), QString::from(detected.trim()), has_motion, additional_data));
                });
            } else if self.loading_gyro_in_progress {
                // The load this one replaced won't report that it finished anymore
                self.loading_gyro_in_progress = false;
                self.loading_gyro_in_progress_changed();
            }
        }
    }
    fn load_lens_profile(&mut self, url_or_id: QString) {
        self.replaced_lens_profile = None;
        let (json, filepath, checksum) = {
            if let Err(e) = self.stabilizer.load_lens_profile(&url_or_id.to_string()) {
                self.error(QString::from("An error occurred: %1"), QString::from(e.to_string()), QString::default());
            }
            let lens = self.stabilizer.lens.read();
            (lens.get_json().unwrap_or_default(), lens.path_to_file.clone(), lens.checksum.clone().unwrap_or_default())
        };
        self.lens_loaded = true;
        self.lens_changed();
        self.lens_profile_loaded(QString::from(json), QString::from(filepath), QString::from(checksum));
        self.request_recompute();
    }
    /// Drops the lens geometry, keeping the settings that don't come from the profile itself (stretch, digital lens)
    fn reset_lens_profile(&mut self) {
        {
            let mut lens = self.stabilizer.lens.write();
            lens.fisheye_params = Default::default();
            lens.calib_dimension = Default::default();
            lens.distortion_model = None;
            lens.focal_length = None;
            lens.crop_factor = None;
            // If a chessboard calibration was already computed, go back to it
            #[cfg(feature = "opencv")]
            if let Some(ref cal) = *self.stabilizer.lens_calibrator.read() {
                if !cal.used_points.is_empty() {
                    lens.set_from_calibrator(cal);
                }
            }
        }
        self.lens_loaded = false;
        self.lens_changed();
        self.request_recompute();
    }
    /// Replaces the lens with a distortion-free one of this 35 mm equivalent focal length (`LensProfile::from_focal_length`),
    /// for a file with no profile or an unofficial one. It's the lens of the project then, saved in it like any profile
    fn load_focal_length_profile(&mut self, focal_length_35mm: f64) {
        let size = self.stabilizer.params.read().size;
        let Some(profile) = core::lens_profile::LensProfile::from_focal_length(size.0, size.1, focal_length_35mm) else { return; };
        let json = profile.get_json().unwrap_or_default();
        let replaced = std::mem::replace(&mut *self.stabilizer.lens.write(), profile);
        // An unofficial profile comes back with `restore_lens_profile`. A generated one is official, so a new focal
        // length keeps the profile the first one replaced, and one kept from the previous file is nothing to go back to
        if self.lens_loaded && !replaced.official {
            self.replaced_lens_profile = Some(replaced);
        }
        self.lens_loaded = true;
        self.lens_changed();
        self.lens_profile_loaded(QString::from(json), QString::default(), QString::default());
        self.request_recompute();
    }
    /// Puts back the unofficial profile `load_focal_length_profile` replaced, or no profile when it replaced none
    fn restore_lens_profile(&mut self) {
        let Some(lens) = self.replaced_lens_profile.take() else {
            self.reset_lens_profile();
            return;
        };
        let (json, filepath, checksum) = (lens.get_json().unwrap_or_default(), lens.path_to_file.clone(), lens.checksum.clone().unwrap_or_default());
        *self.stabilizer.lens.write() = lens;
        self.lens_loaded = true;
        self.lens_changed();
        self.lens_profile_loaded(QString::from(json), QString::from(filepath), QString::from(checksum));
        self.request_recompute();
    }
    /// Unloads the profile with everything it brought, stretch and digital lens too (`reset_lens_profile` keeps those for
    /// the calibrator), so it doesn't stay for the next file either. An empty `lens_profile_loaded` tells the UI there's none
    fn clear_lens_profile(&mut self) {
        self.replaced_lens_profile = None;
        *self.stabilizer.lens.write() = Default::default();
        self.lens_loaded = false;
        self.lens_changed();
        self.lens_profile_loaded(QString::default(), QString::default(), QString::default());
        self.request_recompute();
    }
    fn load_default_preset(&mut self) {
        // Assumes regular filesystem
        let local_path = fpvflow_core::lens_profile_database::LensProfileDatabase::get_path().join("default.gyroflow");

        let settings_path = fpvflow_core::settings::data_dir().join("lens_profiles").join("default.gyroflow");
        if settings_path.exists() {
            self.import_gyroflow_file(QUrl::from(QString::from(filesystem::path_to_url(&settings_path.to_string_lossy()))));
        } else if local_path.exists() {
            self.import_gyroflow_file(QUrl::from(QString::from(filesystem::path_to_url(&local_path.to_string_lossy()))));
        }
    }
    fn get_preset_contents(&mut self, url_or_id: QString) -> QString {
        let db = self.stabilizer.lens_profile_db.read();
        QString::from(db.get_preset_by_id(&url_or_id.to_string()).unwrap_or_default())
    }

    fn set_preview_resolution(&mut self, target_height: i32, player: QJSValue) {
        self.preview_resolution = target_height;
        if let Some(vid) = player.to_qobject::<MDKVideoItem>() {
            let vid = unsafe { &mut *vid.as_ptr() }; // vid.borrow_mut()

            // fn aligned_to_8(mut x: u32) -> u32 { if x % 8 != 0 { x += 8 - x % 8; } x }

            if !self.stabilizer.input_file.read().url.is_empty() {
                let h = if target_height > 0 { target_height as u32 } else { vid.videoHeight };
                let ratio = vid.videoHeight as f64 / h as f64;
                let new_w = (vid.videoWidth as f64 / ratio).floor() as u32;
                let new_h = (vid.videoHeight as f64 / (vid.videoWidth as f64 / new_w as f64)).floor() as u32;
                ::log::info!("surface size: {}x{}", new_w, new_h);

                self.chart_data_changed();

                vid.setSurfaceSize(new_w, new_h);
                vid.setRotation(vid.getRotation());
                // vid.setCurrentFrame(vid.currentFrame);
            }
        }
    }

    fn set_processing_resolution(&mut self, target_height: i32) {
        self.processing_resolution = target_height;
        self.stabilizer.pose_estimator.clear();
        self.chart_data_changed();
    }

    fn set_integration_method(&mut self, index: usize) {
        let finished = util::qt_queued_callback(QPointer::from(self as &Self), |this, _| {
            this.chart_data_changed();
            this.request_recompute();
        });

        let stab = self.stabilizer.clone();

        if stab.gyro.read().integration_method == index {
            return;
        }

        core::run_threaded(move || {
            stab.invalidate_ongoing_computations();
            // Integrated with the lock released (`GyroSource::integrate_shared`)
            stab.set_integration_method(index);
            finished(());
        });
    }

    fn set_preview_pipeline(&self, index: i32) {
        self.preview_pipeline.store(index as usize, SeqCst);
    }

    fn set_prevent_recompute(&self, v: bool) {
        self.stabilizer.prevent_recompute.store(v, SeqCst);
    }

    fn set_gpu_decoding(&self, enabled: bool) {
        self.stabilizer.set_gpu_decoding(enabled);
    }

    fn reset_player(&self, player: QJSValue) {
        if let Some(vid) = player.to_qobject::<MDKVideoItem>() {
            let vid = unsafe { &mut *vid.as_ptr() }; // vid.borrow_mut()
            vid.onResize(Box::new(|_, _| { }));
            vid.onProcessTexture(Box::new(|_, _, _, _, _, _, _, _, _, _| -> bool {
                false
            }));
            vid.onProcessPixels(Box::new(|_, _, _, _, _, _| -> (u32, u32, u32, *mut u8) {
                (0, 0, 0, std::ptr::null_mut())
            }));
            vid.readyForProcessing(Box::new(|| -> bool { false }));
        }
    }
    fn init_player(&self, player: QJSValue) {
        use fpvflow_core::stabilization::RGBA8;

        if let Some(vid) = player.to_qobject::<MDKVideoItem>() {
            let vid1 = unsafe { &mut *vid.as_ptr() }; // vid.borrow_mut()
            let vid = unsafe { &mut *vid.as_ptr() }; // vid.borrow_mut()

            let bg_color = vid.getBackgroundColor().get_rgba_f();
            self.stabilizer.params.write().background = Vector4::new(bg_color.0 as f32, bg_color.1 as f32, bg_color.2 as f32, bg_color.3 as f32);
            {
                let mut stab = self.stabilizer.stabilization.write();
                stab.kernel_flags.set(KernelParamsFlags::DRAWING_ENABLED, true);
                stab.cache_frame_transform = true;
            }
            let request_recompute = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, _: ()| {
                this.request_recompute();
            });
            let stab = self.stabilizer.clone();
            vid.onResize(Box::new(move |width, height| {
                let current_size = stab.params.read().size;
                if current_size.0 != width as usize || current_size.1 != height as usize {
                    stab.init_size();
                    request_recompute(());
                }
            }));

            use fpvflow_core::gpu::{ BufferDescription, Buffers, BufferSource };

            let stab = self.stabilizer.clone();
            vid.readyForProcessing(Box::new(move || -> bool {
                !stab.params.is_locked_exclusive() && !stab.stabilization.is_locked_exclusive()
            }));
            let stab = self.stabilizer.clone();
            let preview_pipeline = self.preview_pipeline.clone();
            let out_pixels = RefCell::new(Vec::new());
            let update_info = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, (fov, minimal_fov, focal_length, info): (f64, f64, Option<f64>, QString)| {
                this.current_fov = fov;
                this.current_minimal_fov = minimal_fov;
                this.current_focal_length = focal_length.unwrap_or_default();
                this.processing_info = info;
                this.processing_info_changed();
            });
            let update_info2 = update_info.clone();

            #[allow(unused_variables)]
            vid.onProcessTexture(Box::new(move |frame, timestamp_ms, width, height, backend_id, ptr1, ptr2, ptr3, ptr4, ptr5| -> bool {
                if width < 4 || height < 4 || backend_id == 0 { return false; }

                if !stab.params.read().stab_enabled { return true; }

                let _time = std::time::Instant::now();

                if preview_pipeline.load(SeqCst) == 0 {
                    let mut buffers = Buffers{
                        input:  BufferDescription { size: (width as usize, height as usize, width as usize * 4), ..Default::default() },
                        output: BufferDescription { size: (width as usize, height as usize, width as usize * 4), ..Default::default() },
                    };

                    let (offset, fps) = {
                        let params = stab.params.read();
                        (params.frame_offset, params.fps)
                    };
                    let frame = (frame as i32 + offset).max(0) as u32;
                    let timestamp_ms = timestamp_ms + (offset as f64 / fps * 1000.0).round();

                    if let Some(ret) = qrhi_undistort::render(vid1.get_mdkplayer(), timestamp_ms, frame as usize, width, height, stab.clone(), &mut buffers) {
                        update_info2((ret.fov, ret.minimal_fov, ret.focal_length, QString::from(format!("Processing {}x{} using {} took {:.2}ms", width, height, ret.backend, _time.elapsed().as_micros() as f64 / 1000.0))));
                    } else {
                        update_info2((1.0, 1.0, None, QString::from("---")));
                    }
                    return true;
                }

                if preview_pipeline.load(SeqCst) > 1 { return false; }

                let size = (width as usize, height as usize, width as usize * 4);

                let mut buffers =
                    match backend_id {
                        1 => { // OpenGL, ptr1: texture, ptr2: opengl context
                            Some((Buffers {
                                input: BufferDescription {
                                    size,
                                    data: BufferSource::OpenGL {
                                        texture: ptr1 as u32,
                                        context: ptr2 as *mut std::ffi::c_void
                                    }, ..Default::default()
                                },
                                output: BufferDescription {
                                    size,
                                    data: BufferSource::OpenGL {
                                        texture: ptr1 as u32,
                                        context: ptr2 as *mut std::ffi::c_void
                                    }, ..Default::default()
                                },
                            },
                            "OpenGL"))
                        },
                        #[cfg(any(target_os = "macos", target_os = "ios"))]
                        2 => { // Metal, ptr1: texture, ptr2: device, ptr3: command queue
                            Some((Buffers {
                                input: BufferDescription {
                                    size,
                                    data: BufferSource::Metal { texture: ptr1 as *mut std::ffi::c_void, command_queue: ptr3 as *mut std::ffi::c_void }, ..Default::default()
                                },
                                output: BufferDescription {
                                    size,
                                    texture_copy: true,
                                    data: BufferSource::Metal { texture: ptr1 as *mut std::ffi::c_void, command_queue: ptr3 as *mut std::ffi::c_void }, ..Default::default()
                                },
                            },
                            "Metal"))
                        },
                        #[cfg(target_os = "windows")]
                        3 => { // D3D11, ptr1: texture, ptr2: device, ptr3: device context
                            Some((Buffers {
                                input: BufferDescription {
                                    size,
                                    texture_copy: true,
                                    data: BufferSource::DirectX11 {
                                        texture: ptr1 as *mut std::ffi::c_void,
                                        device:  ptr2 as *mut std::ffi::c_void,
                                        device_context: ptr3 as *mut std::ffi::c_void
                                    }, ..Default::default()
                                },
                                output: BufferDescription {
                                    size,
                                    texture_copy: true,
                                    data: BufferSource::DirectX11 {
                                        texture: ptr1 as *mut std::ffi::c_void,
                                        device:  ptr2 as *mut std::ffi::c_void,
                                        device_context: ptr3 as *mut std::ffi::c_void
                                    }, ..Default::default()
                                },
                            },
                            "DirectX11"))
                        },
                        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
                        4 => { // Vulkan, ptr1: VkImage, ptr2: VkDevice, ptr3: VkCommandBuffer, ptr4: VkPhysicalDevice, ptr5: VkInstance
                            Some((Buffers {
                                input: BufferDescription {
                                    size,
                                    texture_copy: false,
                                    data: BufferSource::Vulkan { texture: ptr1, device: ptr2, physical_device: ptr4, instance: ptr5 },
                                    ..Default::default()
                                },
                                output: BufferDescription {
                                    size,
                                    texture_copy: true,
                                    data: BufferSource::Vulkan { texture: ptr1, device: ptr2, physical_device: ptr4, instance: ptr5 },
                                    ..Default::default()
                                },
                            },
                            "Vulkan"))
                        }
                        _ => None
                    };

                if let Some((ref mut buffers, backend)) = buffers {
                    match stab.process_pixels::<RGBA8>((timestamp_ms * 1000.0).round() as i64, Some(frame as usize), buffers) {
                        Ok(ret) =>  {
                            update_info2((ret.fov, ret.minimal_fov, ret.focal_length, QString::from(format!("Processing {}x{} using {backend}->{} took {:.2}ms", width, height, ret.backend, _time.elapsed().as_micros() as f64 / 1000.0))));
                            return true;
                        },
                        Err(e) => {
                            ::log::error!("Failed to process pixels: {e:?}");
                        }
                    }
                }

                update_info2((1.0, 1.0, None, QString::from("---")));
                false
            }));

            let stab = self.stabilizer.clone();
            let update_info2 = update_info.clone();
            vid.onProcessPixels(Box::new(move |frame, timestamp_ms, width, height, stride, pixels: &mut [u8]| -> (u32, u32, u32, *mut u8) {
                let _time = std::time::Instant::now();

                // TODO: cache in atomics instead of locking the mutex every time
                let params = stab.params.read();
                if !params.stab_enabled { return (0, 0, 0, std::ptr::null_mut()); }
                let (ow, oh) = params.output_size;
                let os = ow * 4; // Assume RGBA8 - 4 bytes per pixel
                drop(params);

                let mut out_pixels = out_pixels.borrow_mut();
                out_pixels.resize_with(os*oh, u8::default);

                let ret = stab.process_pixels::<RGBA8>((timestamp_ms * 1000.0).round() as i64, Some(frame as usize), &mut Buffers {
                    input: BufferDescription {
                        size: (width as usize, height as usize, stride as usize),
                        data: BufferSource::Cpu { buffer: pixels },
                        ..Default::default()
                    },
                    output: BufferDescription {
                        size: (ow, oh, os),
                        data: BufferSource::Cpu { buffer: &mut out_pixels },
                        ..Default::default()
                    },
                });
                match ret {
                    Ok(bk) => {
                        update_info2((bk.fov, bk.minimal_fov, bk.focal_length, QString::from(format!("Processing {}x{} using {} took {:.2}ms", width, height, bk.backend, _time.elapsed().as_micros() as f64 / 1000.0))));
                        (ow as u32, oh as u32, os as u32, out_pixels.as_mut_ptr())
                    },
                    Err(_) => {
                        update_info2((1.0, 1.0, None, QString::from("---")));
                        (0, 0, 0, std::ptr::null_mut())
                    }
                }
            }));
        }
    }

    fn set_background_color(&mut self, color: QString, player: QJSValue) {
        if let Some(vid) = player.to_qobject::<MDKVideoItem>() {
            let vid = unsafe { &mut *vid.as_ptr() }; // vid.borrow_mut()

            let color = QColor::from_name(&color.to_string());
            vid.setBackgroundColor(color);

            let bg = color.get_rgba_f();
            self.stabilizer.set_background_color(Vector4::new(bg.0 as f32, bg.1 as f32, bg.2 as f32, bg.3 as f32));
            self.request_recompute();
        }
    }

    // ---- Color LUT ----

    fn load_color_lut(&mut self, url: QUrl) {
        let url = util::qurl_to_encoded(url);
        self.apply_color_lut(&url);
    }

    fn load_color_lut_url(&mut self, url: QString) {
        self.apply_color_lut(&url.to_string());
    }

    /// Shared by both entry points: parse, report, and repaint.
    fn apply_color_lut(&mut self, url: &str) {
        match self.stabilizer.load_color_lut(url) {
            Ok(()) => {
                // The LUT is a per-pixel change, so the stabilization data stays
                // valid - only the frame has to be drawn again.
                self.request_recompute();
                self.color_lut_changed(true, QString::default());
            }
            Err(e) => {
                ::log::error!("Failed to load the color LUT {url}: {e}");
                self.color_lut_changed(false, QString::from(e.to_string()));
            }
        }
    }

    fn clear_color_lut(&mut self) {
        self.stabilizer.clear_color_lut();
        self.request_recompute();
        self.color_lut_changed(true, QString::default());
    }

    fn get_color_lut_url(&self) -> QString {
        QString::from(self.stabilizer.color_lut_path())
    }

    fn get_color_lut_path(&self) -> QString {
        let path = self.stabilizer.color_lut_path();
        if path.is_empty() { return QString::default(); }
        QString::from(fpvflow_core::filesystem::display_url(&path))
    }

    fn set_color_lut_amount(&mut self, amount: f64) {
        self.stabilizer.set_color_lut_amount(amount as f32);
        self.request_recompute();
    }

    fn get_color_lut_amount(&self) -> f64 {
        self.stabilizer.color_lut_amount() as f64
    }

    fn set_color_adjustment(&mut self, name: QString, value: f64) {
        self.stabilizer.set_color_adjustment(&name.to_string(), value as f32);
        self.request_recompute();
    }

    fn get_color_adjustment(&self, name: QString) -> f64 {
        self.stabilizer.color_adjustment(&name.to_string()) as f64
    }

    fn reset_color_adjustments(&mut self) {
        self.stabilizer.reset_color_adjustments();
        self.request_recompute();
    }

    fn list_color_luts(&self, folder_url: QString) -> QString {
        let folder = folder_url.to_string();
        if folder.is_empty() { return QString::default(); }

        // list_folder returns directories too, so the extension filter is what
        // keeps them out - and it is case-insensitive because .CUBE is common.
        let mut entries: Vec<_> = fpvflow_core::filesystem::list_folder(&folder)
            .into_iter()
            .filter(|(name, _)| name.to_ascii_lowercase().ends_with(".cube"))
            .map(|(name, url)| serde_json::json!({ "name": name, "url": url }))
            .collect();

        // Sorted by name: read_dir order is whatever the filesystem returns, and
        // a list that reshuffles between launches is hard to use.
        entries.sort_by(|a, b| {
            let (x, y) = (a["name"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""));
            x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase())
        });

        QString::from(serde_json::Value::Array(entries).to_string())
    }

    fn get_color_lut_info(&self) -> QString {
        let size = self.stabilizer.color_lut_size();
        if size == 0 { return QString::default(); }
        QString::from(serde_json::json!({
            "size":  size,
            "title": self.stabilizer.color_lut_title(),
        }).to_string())
    }

    fn set_smoothing_method(&mut self, index: usize) -> QJsonArray {
        let params = util::serde_json_to_qt_array(&self.stabilizer.set_smoothing_method(index));
        self.request_recompute();
        self.chart_data_changed();
        params
    }
    fn set_smoothing_param(&mut self, name: QString, val: f64) {
        self.stabilizer.set_smoothing_param(&name.to_string(), val);
        self.chart_data_changed();
        self.request_recompute();
    }
    wrap_simple_method!(set_horizon_lock, lock_percent: f64, roll: f64, lock_pitch: bool, pitch: f64, automatic_lock: bool, turn_threshold: f64, turn_smoothing_ms: f64, turn_multiplier: f64, tilt_accel_limit: f64; recompute; chart_data_changed);
    wrap_simple_method!(set_use_gravity_vectors, v: bool; recompute; chart_data_changed);
    wrap_simple_method!(set_horizon_lock_integration_method, v: i32; recompute; chart_data_changed);
    pub fn get_smoothing_algs(&self) -> QVariantList {
        self.stabilizer.get_smoothing_algs().into_iter().map(QString::from).collect()
    }
    fn get_smoothing_status(&self) -> QJsonArray {
        util::serde_json_to_qt_array(&self.stabilizer.get_smoothing_status())
    }
    fn get_smoothing_max_angles(&self) -> QJsonArray {
        let max_angles = self.stabilizer.get_smoothing_max_angles();
        util::serde_json_to_qt_array(&serde_json::json!([max_angles.0, max_angles.1, max_angles.2]))
    }

    fn recompute_threaded(&mut self) {
        if self.stabilizer.params.read().duration_ms <= 0.0 { return; }
        // The recompute brings the optical correction up to date with the sync, the lens and the frame timing, which
        // may switch it on or off
        let optical_applied = self.stabilizer.gyro.read().optical_correction_applied;
        let id = self.stabilizer.recompute_threaded(util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, (id, _discarded): (u64, bool)| {
            if !this.ongoing_computations.contains(&id) {
                ::log::error!("Unknown compute_id: {}", id);
            }
            this.ongoing_computations.remove(&id);
            let finished = this.ongoing_computations.is_empty();

            this.compute_progress(id, if finished { 1.0 } else { 0.0 });
        }));
        self.ongoing_computations.insert(id);

        self.compute_progress(id, 0.0);

        if self.stabilizer.gyro.read().optical_correction_applied != optical_applied {
            self.chart_data_changed();
            self.optical_correction_changed();
        }
        // Tracks taken out (or put back) while the analysis was out of date, and now it isn't: measured now, or they'd
        // look taken out of a correction that still has them
        if self.optical_remeasures == 0 && self.stabilizer.optical_tracks_unmeasured() {
            self.remeasure_optical_correction();
        }
    }

    fn cancel_current_operation(&mut self) {
        self.cancel_flag.store(true, SeqCst);
        self.telemetry_cancel_flag.store(true, SeqCst);
    }

    /// Cancels the telemetry load in progress, if any, and returns the id and cancel flag of a new one.
    /// Clicking through videos while they load used to run the loads at the same time, and whichever finished last
    /// wrote its motion data and lens, even of a video that was no longer loaded. Now only the latest load's progress
    /// and results reach the UI and the stabilizer, and the loads run one after another (see `telemetry_queue`).
    fn begin_telemetry_load(&mut self) -> (usize, Arc<AtomicBool>) {
        self.telemetry_cancel_flag.store(true, SeqCst);
        self.telemetry_cancel_flag = Arc::new(AtomicBool::new(false));
        (self.telemetry_load_id.fetch_add(1, SeqCst) + 1, self.telemetry_cancel_flag.clone())
    }

    fn export_gyroflow_file(&self, url: QUrl, typ: QString, additional_data: QJsonObject) {
        let url = util::qurl_to_encoded(url);
        let typ_str = typ.clone();
        let typ = core::GyroflowProjectType::from_str(&typ.to_string()).unwrap();

        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            fpvflow_core::settings::set("lastProject", filesystem::url_to_path(&url).into());
        }
        let finished = util::qt_queued_callback(QPointer::from(self as &Self), move |this, (res, arg): (&str, String)| {
            match res {
                "ok" => this.message(QString::from("Gyroflow file exported to %1."), QString::from(format!("<b>{}</b>", filesystem::display_url(&arg))), QString::default(), QString::from("gyroflow-exported")),
                "location" => this.request_location(QString::from(arg), typ_str.clone()),
                "err" => this.error(QString::from("An error occurred: %1"), QString::from(arg), QString::default()),
                _ => { }
            }
            this.request_recompute();
        });

        let lens_checksum = self.stabilizer.lens.read().checksum.clone();

        let stab = self.stabilizer.clone();
        core::run_threaded(move || {

            util::report_lens_profile_usage(lens_checksum);

            match stab.export_gyroflow_file(&url, typ, &additional_data.to_json().to_string()) {
                Ok(_) => finished(("ok", url.to_string())),
                Err(core::GyroflowCoreError::IOError(ref e)) if e.kind() == std::io::ErrorKind::PermissionDenied => finished(("location", url.to_string())),
                Err(e) => finished(("err", e.to_string()))
            }
        });
    }

    fn export_gyroflow_data(&self, typ: QString, additional_data: QJsonObject) -> QString {
        let typ = core::GyroflowProjectType::from_str(&typ.to_string()).unwrap();

        util::report_lens_profile_usage(self.stabilizer.lens.read().checksum.clone());

        QString::from(self.stabilizer.export_gyroflow_data(typ, &additional_data.to_json().to_string(), None).unwrap_or_default())
    }

    fn get_version_from_gyroflow_file(&mut self, url: QUrl) -> u32 {
        let url = util::qurl_to_encoded(url);
        let mut version = 0;
        if let Ok(data) = filesystem::read(&url) {
            if let Ok(serde_json::Value::Object(obj)) = serde_json::from_slice(&data) {
                if let Some(v) = obj.get("version").and_then(|x| x.as_u64()) {
                    version = v as u32;
                }
            } else {
                ::log::error!("Failed to parse json: {}", unsafe { std::str::from_utf8_unchecked(&data) });
            }
        }
        version
    }
    /// The project's video and motion data file, and "1" when the motion data file is loaded with all of its metadata
    fn get_urls_from_gyroflow_file(&mut self, url: QUrl) -> QStringList {
        let url = util::qurl_to_encoded(url);
        let mut ret = vec![QString::default(); 3];
        if let Ok(data) = filesystem::read(&url) {
            if let Ok(serde_json::Value::Object(obj)) = serde_json::from_slice(&data) {
                let mut org_video_url = obj.get("videofile").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if !org_video_url.is_empty() && !org_video_url.contains("://") {
                    org_video_url = filesystem::path_to_url(&org_video_url);
                }
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                if let Some(v) = obj.get("videofile_bookmark").and_then(|x| x.as_str()).filter(|x| !x.is_empty()) {
                    let (resolved, _is_stale) = filesystem::apple::resolve_bookmark(v, Some(&url));
                    if !resolved.is_empty() { org_video_url = resolved; }
                }

                if let Some(seq_start) = obj.get("image_sequence_start").and_then(|x| x.as_i64()) {
                    self.image_sequence_start = seq_start as i32;
                }
                if let Some(seq_fps) = obj.get("image_sequence_fps").and_then(|x| x.as_f64()) {
                    self.image_sequence_fps = seq_fps;
                }
                if !org_video_url.is_empty() {
                    let video_path = StabilizationManager::get_new_videofile_url(&org_video_url, Some(&url), self.image_sequence_start as u32);
                    ret[0] = QString::from(video_path);
                }

                if let Some(serde_json::Value::Object(gyro)) = obj.get("gyro_source") {
                    let mut gyro_url = gyro.get("filepath").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    if !gyro_url.is_empty() && !gyro_url.contains("://") {
                        gyro_url = filesystem::path_to_url(&gyro_url);
                    }
                    #[cfg(any(target_os = "macos", target_os = "ios"))]
                    if let Some(v) = obj.get("filepath_bookmark").and_then(|x| x.as_str()).filter(|x| !x.is_empty()) {
                        let (resolved, _is_stale) = filesystem::apple::resolve_bookmark(v, Some(&url));
                        if !resolved.is_empty() { gyro_url = resolved; }
                    }

                    if !gyro_url.is_empty() {
                        let gyro_url = StabilizationManager::get_new_videofile_url(&gyro_url, Some(&url), self.image_sequence_start as u32);
                        ret[1] = QString::from(gyro_url);
                    }
                    if gyro.get("all_metadata").and_then(|x| x.as_bool()).unwrap_or_default() {
                        ret[2] = QString::from("1");
                    }
                }
            } else {
                ::log::error!("Failed to parse json: {}", unsafe { std::str::from_utf8_unchecked(&data) });
            }
        }
        QStringList::from_iter(ret.into_iter())
    }

    fn import_gyroflow_file(&mut self, url: QUrl) {
        let url = util::qurl_to_encoded(url);
        let (load_id, cancel_flag) = self.begin_telemetry_load();
        let current_load_id = self.telemetry_load_id.clone();
        let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, progress: f64| {
            if this.telemetry_load_id.load(SeqCst) != load_id { return; }
            this.loading_gyro_in_progress = progress < 1.0;
            this.loading_gyro_progress(progress);
            this.loading_gyro_in_progress_changed();
        });
        let finished = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, obj: Result<serde_json::Value, fpvflow_core::GyroflowCoreError>| {
            if this.telemetry_load_id.load(SeqCst) != load_id { return; }
            this.loading_gyro_in_progress = false;
            this.loading_gyro_progress(1.0);
            this.loading_gyro_in_progress_changed();

            let obj = this.import_gyroflow_internal(obj);
            this.gyroflow_file_loaded(obj);
            this.project_file_url_changed();
        });

        let stab = self.stabilizer.clone();
        self.cancel_flag.store(true, SeqCst); // Other operations still running on the previous project
        self.telemetry_queue.run(move || {
            if current_load_id.load(SeqCst) != load_id { return; } // Replaced by a newer load while it waited
            finished(stab.import_gyroflow_file(&url, false, progress, cancel_flag, false));
        });
    }
    fn import_gyroflow_data(&mut self, data: QString) {
        let (load_id, cancel_flag) = self.begin_telemetry_load();
        let current_load_id = self.telemetry_load_id.clone();
        let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, progress: f64| {
            if this.telemetry_load_id.load(SeqCst) != load_id { return; }
            this.loading_gyro_in_progress = progress < 1.0;
            this.loading_gyro_progress(progress);
            this.loading_gyro_in_progress_changed();
        });
        let finished = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, obj: Result<serde_json::Value, fpvflow_core::GyroflowCoreError>| {
            if this.telemetry_load_id.load(SeqCst) != load_id { return; }
            this.loading_gyro_in_progress = false;
            this.loading_gyro_progress(1.0);
            this.loading_gyro_in_progress_changed();

            let obj = this.import_gyroflow_internal(obj);
            this.gyroflow_file_loaded(obj);
        });

        let stab = self.stabilizer.clone();
        self.cancel_flag.store(true, SeqCst); // Other operations still running on the previous project
        self.telemetry_queue.run(move || {
            if current_load_id.load(SeqCst) != load_id { return; } // Replaced by a newer load while it waited
            let mut is_preset = false;
            finished(stab.import_gyroflow_data(data.to_string().as_bytes(), false, None, progress, cancel_flag, &mut is_preset, false));
        });
    }
    fn import_gyroflow_internal(&mut self, result: Result<serde_json::Value, fpvflow_core::GyroflowCoreError>) -> QJsonObject {
        match result {
            Ok(thin_obj) => {
                if thin_obj.as_object().unwrap().contains_key("calibration_data") {
                    self.replaced_lens_profile = None;
                    // A project saved with no profile (never loaded, or cleared) has an empty one
                    let lens_json = {
                        let lens = self.stabilizer.lens.read();
                        self.lens_loaded = !lens.fisheye_params.camera_matrix.is_empty();
                        if self.lens_loaded { lens.get_json().unwrap_or_default() } else { String::new() }
                    };
                    self.lens_changed();
                    self.lens_profile_loaded(QString::from(lens_json), QString::default(), QString::default());
                }
                self.update_offset_model();
                self.request_recompute();
                self.chart_data_changed();
                self.keyframes_changed();
                util::serde_json_to_qt_object(&thin_obj)
            },
            Err(e) => {
                self.error(QString::from("An error occurred: %1"), QString::from(e.to_string()), QString::default());
                QJsonObject::default()
            }
        }
    }

    fn set_output_size(&self, w: usize, h: usize) {
        if self.stabilizer.set_output_size(w, h) {
            self.stabilizer.recompute_undistortion();
            self.request_recompute();
        }
    }

    wrap_simple_method!(override_video_fps,         v: f64, r: bool; recompute; update_offset_model);
    wrap_simple_method!(set_video_rotation,         v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_stab_enabled,           v: bool);
    wrap_simple_method!(set_show_detected_features, v: bool);
    wrap_simple_method!(set_show_optical_flow,      v: bool);
    wrap_simple_method!(set_digital_lens_name,      v: String; recompute);
    wrap_simple_method!(set_digital_lens_param,     i: usize, v: f64; recompute);
    wrap_simple_method!(set_fov_overview,       v: bool; recompute);
    wrap_simple_method!(set_show_safe_area,     v: bool; recompute);
    wrap_simple_method!(set_fov,                v: f64; recompute; chart_data_changed);
    wrap_simple_method!(set_frame_readout_time, v: f64; recompute);
    wrap_simple_method!(set_frame_readout_direction, v: i32; recompute);
    wrap_simple_method!(set_adaptive_zoom,      v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_max_zoom,           v: f64, i: usize; recompute; zooming_data_changed);
    wrap_simple_method!(set_fixed_zoom,         v: bool; recompute; zooming_data_changed);
    wrap_simple_method!(set_zoom_limit_whole_clip, v: bool; recompute; zooming_data_changed);
    wrap_simple_method!(set_zooming_center_x,   v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_zooming_center_y,   v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_additional_rotation_x,v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_additional_rotation_y,v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_additional_rotation_z,v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_additional_translation_x,v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_additional_translation_y,v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_additional_translation_z,v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_zooming_method,     v: i32; recompute; zooming_data_changed);
    wrap_simple_method!(set_of_method,          v: u32; recompute; chart_data_changed);

    wrap_simple_method!(set_lens_correction_amount,    v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_output_projection,         v: i32; recompute; zooming_data_changed);
    wrap_simple_method!(set_frame_offset,              v: i32; recompute);
    wrap_simple_method!(set_light_refraction_coefficient, v: f64; recompute; zooming_data_changed);
    wrap_simple_method!(set_input_horizontal_stretch,  v: f64; recompute);
    wrap_simple_method!(set_lens_is_asymmetrical,      v: bool; recompute);
    wrap_simple_method!(set_input_vertical_stretch,    v: f64; recompute);
    wrap_simple_method!(set_background_mode,           v: i32; recompute);
    wrap_simple_method!(set_background_margin,         v: f64; recompute);
    wrap_simple_method!(set_background_margin_feather, v: f64; recompute);
    wrap_simple_method!(set_video_speed,               v: f64, s: bool, z: bool, zl: bool; recompute; zooming_data_changed);

    wrap_simple_method!(set_offset, timestamp_us: i64, offset_ms: f64; recompute; update_offset_model);
    wrap_simple_method!(clear_offsets,; recompute; update_offset_model);
    wrap_simple_method!(remove_offset, timestamp_us: i64; recompute; update_offset_model);

    wrap_simple_method!(set_imu_lpf, v: f64; recompute; chart_data_changed);
    wrap_simple_method!(set_imu_median_filter, size: i32; recompute; chart_data_changed);
    wrap_simple_method!(set_gyrogate_filter, enabled: bool, strength: f64; recompute; chart_data_changed);
    wrap_simple_method!(set_imu_rotation, pitch_deg: f64, roll_deg: f64, yaw_deg: f64; recompute; chart_data_changed);
    wrap_simple_method!(set_acc_rotation, pitch_deg: f64, roll_deg: f64, yaw_deg: f64; recompute; chart_data_changed);
    wrap_simple_method!(set_imu_orientation, v: String; recompute; chart_data_changed);
    wrap_simple_method!(set_sync_lpf, v: f64; recompute; chart_data_changed);
    wrap_simple_method!(set_imu_bias, bx: f64, by: f64, bz: f64; recompute; chart_data_changed);
    wrap_simple_method!(recompute_gyro,; recompute; chart_data_changed);
    wrap_simple_method!(set_optical_correction_enabled, enabled: bool; recompute; chart_data_changed);

    fn clear_optical_correction(&mut self) {
        self.stabilizer.clear_optical_correction();
        self.request_recompute();
        self.chart_data_changed();
        self.optical_correction_changed();
        self.optical_tracks_changed();
    }
    /// Sets the file's own motion data aside, for the motion measured from the video, or brings it back
    fn set_ignore_file_motion(&mut self, ignore: bool) {
        if self.stabilizer.set_ignore_file_motion(ignore) {
            self.stabilizer.invalidate_zooming();
            self.request_recompute();
            self.update_offset_model();
            self.optical_correction_changed();
        }
    }
    fn set_optical_correction_strength(&mut self, strength: f64) {
        let refit = self.stabilizer.set_optical_correction_strength(strength);
        self.refit_optical_correction(refit);
    }
    fn set_optical_correction_per_frame(&mut self, per_frame: bool) {
        let refit = self.stabilizer.set_optical_correction_per_frame(per_frame);
        self.refit_optical_correction(refit);
    }
    /// "klt", "dis" or "gmflow", for the next analysis
    fn set_optical_tracking(&mut self, method: String) {
        if self.stabilizer.set_optical_tracking(&method) {
            self.optical_correction_changed();
        }
    }
    /// Refits the correction to the measurements of the last analysis after a change of its settings, when they're
    /// still around (`refit`): a fraction of a second, off the UI thread
    fn refit_optical_correction(&mut self, refit: bool) {
        if !refit {
            return self.optical_correction_changed();
        }
        let done = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, result: Result<bool, String>| {
            match result {
                Ok(true) => {
                    this.stabilizer.invalidate_zooming();
                    this.request_recompute();
                    this.chart_data_changed();
                },
                Ok(false) => { },
                Err(e) => this.error(QString::from("An error occurred: %1"), QString::from(e), QString::default()),
            }
            this.optical_correction_changed();
        });
        let stabilizer = self.stabilizer.clone();
        core::run_threaded(move || done(stabilizer.refit_optical_correction()));
    }
    fn optical_correction_info(&self) -> QString {
        QString::from(self.stabilizer.optical_correction_info().to_string())
    }
    /// Where the last analysis tracked points in the frame at `timestamp_us` (the file's own time), for the point editor:
    /// `[x, y, state, track, ...]`, relative to the frame (the stabilized one with `stabilized`), `state` as `PointState`
    fn optical_tracked_points(&self, timestamp_us: f64, stabilized: bool) -> QString {
        let flat: Vec<f64> = self.stabilizer.optical_tracked_points(timestamp_us.round() as i64, stabilized).into_iter()
            .flat_map(|(id, x, y, s)| [x as f64, y as f64, s as u8 as f64, id as f64]).collect();
        QString::from(serde_json::to_string(&flat).unwrap_or_default())
    }
    /// Looks for the tracks with a point within a box (relative to the frame, the stabilized one with `stabilized`) in
    /// the frame at `timestamp_us` (the file's own time), or within the part of the camera frame the box covers there
    /// in any frame: off the UI thread, every frame of a long clip takes seconds. Returns which search it is, and
    /// `optical_tracks_found` brings what it found (a JSON array of their ids), unless another search or
    /// `cancel_optical_track_search` overtook it
    fn find_optical_tracks_in_rect(&self, timestamp_us: f64, x0: f64, y0: f64, x1: f64, y1: f64, all_frames: bool, stabilized: bool) -> u32 {
        let rect = [x0.min(x1) as f32, y0.min(y1) as f32, x0.max(x1) as f32, y0.max(y1) as f32];
        let search = self.optical_track_search.fetch_add(1, SeqCst).wrapping_add(1);
        let latest = self.optical_track_search.clone();
        let found = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (search, ids): (u32, Vec<u32>)| {
            this.optical_tracks_found(search, QString::from(serde_json::to_string(&ids).unwrap_or_default()));
        });
        let stabilizer = self.stabilizer.clone();
        core::run_threaded(move || {
            let overtaken = || latest.load(SeqCst) != search;
            if let Some(ids) = stabilizer.optical_tracks_in_rect(timestamp_us.round() as i64, rect, all_frames, stabilized, overtaken) {
                found((search, ids));
            }
        });
        search
    }
    fn cancel_optical_track_search(&self) {
        self.optical_track_search.fetch_add(1, SeqCst);
    }
    /// What the stabilized preview draws of the last analysis's tracked points, for the point editor: whether anything,
    /// the tracks selected (a JSON array), and the first `max_trails` of them through the `trail_frames` frames before
    /// and after the one shown. The editor has the frame drawn again
    fn set_optical_points_overlay(&self, shown: bool, selection: String, trail_frames: usize, max_trails: usize) {
        let selection: Vec<u32> = serde_json::from_str(&selection).unwrap_or_default();
        self.stabilizer.set_optical_points_overlay(shown, &selection, trail_frames, max_trails);
    }
    /// Takes the tracks `ids` (a JSON array) out of what the analysis measured, or puts them back (`remove` false).
    /// Returns the ones that weren't already, a JSON array: what an undo changes back
    fn remove_optical_tracks(&mut self, ids: String, remove: bool) -> QString {
        let ids: Vec<u32> = serde_json::from_str(&ids).unwrap_or_default();
        let changed = self.stabilizer.remove_optical_tracks(&ids, remove);
        self.optical_tracks_edited(!changed.is_empty());
        QString::from(serde_json::to_string(&changed).unwrap_or_default())
    }
    fn restore_optical_tracks(&mut self) {
        let changed = self.stabilizer.restore_optical_tracks();
        self.optical_tracks_edited(changed);
    }
    /// The points show the change right away; the correction follows once the analysis is measured again without the
    /// tracks taken out, off the UI thread. A change while that runs overtakes it, and measures again itself
    fn optical_tracks_edited(&mut self, changed: bool) {
        if !changed { return; }
        self.optical_tracks_changed();
        self.optical_correction_changed();
        self.remeasure_optical_correction();
    }
    fn remeasure_optical_correction(&mut self) {
        self.optical_remeasures += 1;
        let done = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, result: Result<bool, String>| {
            this.optical_remeasures = this.optical_remeasures.saturating_sub(1);
            match result {
                Ok(true) => {
                    this.stabilizer.invalidate_zooming();
                    this.request_recompute();
                    this.chart_data_changed();
                },
                Ok(false) => { },
                Err(e) => this.error(QString::from("An error occurred: %1"), QString::from(e), QString::default()),
            }
            this.optical_tracks_changed();
            this.optical_correction_changed();
        });
        let stabilizer = self.stabilizer.clone();
        core::run_threaded(move || done(stabilizer.remeasure_optical_correction()));
    }
    wrap_simple_method!(set_device, v: i32);

    // ---------- External audio ----------

    /// Decodes the chosen file and hands the track to the waveform lane.
    ///
    /// Decoding runs on the UI thread on purpose: even a several minute WAV takes
    /// a fraction of a second, so the result (or the error) is already available
    /// when the method returns, without the callback machinery that video loading
    /// needs.
    fn import_external_audio(&mut self, url: QUrl) {
        let url = util::qurl_to_encoded(url);
        self.load_external_audio(&url, true, 0.0);
    }

    fn import_external_audio_url(&mut self, url: QString, pending_offset_ms: f64) {
        self.load_external_audio(&url.to_string(), false, pending_offset_ms);
    }

    /// Common import path.
    ///
    /// Decoding reads the whole file and builds the mono downmix, which takes
    /// seconds on a long track - so it runs off the UI thread, like every other
    /// long operation in the app.
    ///
    /// `report_errors` separates an explicit user action (which deserves a dialog)
    /// from loading a project automatically (which only logs).
    fn load_external_audio(&mut self, url: &str, report_errors: bool, pending_offset_ms: f64) {
        if self.external_audio_loading { return; }

        let url = url.to_string();
        let url_for_log = url.clone();

        // macOS sandboxes files picked through a dialog: without this the open
        // fails and nothing is loaded (see load_video, which does the same).
        filesystem::start_accessing_url(&url, false);

        let finished = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, res: Result<fpvflow_core::audio::AudioTrack, String>| {
            this.external_audio_loading = false;
            this.external_audio_loading_changed();

            match res {
                Ok(mut track) => {
                    ::log::info!("External audio imported: {} ({})", url_for_log, track.format_summary());
                    track.offset_seconds = pending_offset_ms / 1000.0;

                    // The lane is filled from QML, on the signal: holding a raw
                    // pointer to the item across a thread would dangle if the
                    // panel went away mid-decode.
                    this.external_audio = Some(track);
                    // A new track invalidates the preview file, whatever offset it had.
                    this.external_audio_preview_offset = None;
                    this.external_audio_changed();
                    this.external_audio_imported(true, pending_offset_ms);
                }
                Err(e) => {
                    ::log::error!("Failed to import external audio {}: {}", url_for_log, e);
                    if report_errors {
                        this.error(QString::from("An error occured: %1"), QString::from(e), QString::default());
                    }
                    this.external_audio_imported(false, 0.0);
                }
            }
        });

        self.external_audio_loading = true;
        self.external_audio_loading_changed();

        std::thread::spawn(move || {
            finished(fpvflow_core::audio::decode::decode_file(&url).map_err(|e| e.to_string()));
        });
    }

    fn refresh_audio_waveform(&self, waveform: QJSValue) {
        if let Some(item) = waveform.to_qobject::<TimelineAudioWaveform>() {
            let item = unsafe { &mut *item.as_ptr() };
            item.set_track(self.external_audio.clone());
        }
    }
    /// Removes the imported track and clears the lane.
    fn clear_external_audio(&mut self, waveform: QJSValue) {
        if let Some(item) = waveform.to_qobject::<TimelineAudioWaveform>() {
            let item = unsafe { &mut *item.as_ptr() };
            item.set_track(None);
        }
        if let Some(track) = &self.external_audio {
            filesystem::stop_accessing_url(&track.path, false);
        }
        self.external_audio = None;
        self.external_audio_preview_offset = None;
        self.external_audio_changed();
    }

    /// Detected format of the track, as separate fields so the interface can
    /// translate the units and the format label.
    fn get_external_audio_info(&self) -> QString {
        match &self.external_audio {
            Some(track) => QString::from(serde_json::json!({
                "sample_rate":   track.sample_rate,
                "channels":      track.channels,
                "source_format": track.source_format.key(),
            }).to_string()),
            None => QString::default(),
        }
    }

    /// Path of the loaded track, in readable form.
    fn get_external_audio_path(&self) -> QString {
        match &self.external_audio {
            Some(track) => QString::from(fpvflow_core::filesystem::display_url(&track.path)),
            None => QString::default(),
        }
    }

    /// Internal URL of the track, as it must be stored in the project.
    fn get_external_audio_url(&self) -> QString {
        match &self.external_audio {
            Some(track) => QString::from(track.path.clone()),
            None => QString::default(),
        }
    }

    fn get_external_audio_sample_rate(&self) -> u32 {
        self.external_audio.as_ref().map_or(0, |t| t.sample_rate)
    }

    fn get_external_audio_offset(&self) -> f64 {
        self.external_audio.as_ref().map_or(0.0, |t| t.offset_seconds)
    }

    /// Whether format preservation is on.
    ///
    /// With no track loaded it returns `true`, the default - so the value never
    /// reaches the render suggesting that the loss was accepted.
    fn get_external_audio_preserve_format(&self) -> bool {
        self.external_audio.as_ref().map_or(true, |t| t.preserve_original_format)
    }

    /// Aligns the audio to the video by correlating propeller vibration.
    ///
    /// Compares the energy envelope of the audio in the blade band with the
    /// envelope of the vibration read by the gyroscope. See
    /// `fpvflow_core::audio::features` for why the comparison is done between
    /// energy envelopes and not between spectra.
    fn auto_sync_external_audio(&mut self, auto_band: bool, band_lo_hz: f64, band_hi_hz: f64, highpass_hz: f64) {
        use fpvflow_core::audio::features::FeatureParams;

        if self.external_audio_syncing { return; }

        let Some(track) = &self.external_audio else { return; };
        if track.mono_analysis.is_empty() { return; }

        // Everything the computation needs is copied here, on the UI thread, so
        // the worker never touches the stabilizer or the track.
        let mono = track.mono_analysis.clone();
        let sample_rate = track.sample_rate;
        // The whole file, trims ignored: the offset is relative to its first frame.
        let video_duration_s = self.stabilizer.params.read().duration_ms / 1000.0;

        let params = FeatureParams {
            band_lo_hz: band_lo_hz as f32,
            band_hi_hz: band_hi_hz as f32,
            auto_band,
            highpass_hz: highpass_hz as f32,
        };

        // Gyro side: the samples come from file_metadata, because the GyroSource
        // `raw_imu` field is usually empty (see gyro_source/mod.rs:689).
        let mut gyro_samples: Vec<(f64, [f64; 3])> = {
            let gyro = self.stabilizer.gyro.read();
            let md = gyro.file_metadata.read();
            gyro.raw_imu(&md)
                .iter()
                .filter_map(|x| x.gyro.map(|g| (x.timestamp_ms, g)))
                .collect()
        };

        // Remembered before the fallback below replaces the vector: it is what
        // tells the two motion sources apart later.
        let raw_gyro_count = gyro_samples.len();

        // Angular speed of the aircraft on an even 20 Hz grid, in degrees per
        // second: the rotation between the orientation at each instant and a
        // quarter of a second later. It is the one quantity that separates the
        // ground from the air in the orientation data - on the ground it only
        // drifts (1-2 deg/s on a DJI O4P), in the air it is tens of deg/s.
        let (angular_speed, speed_rate, speed_start_s) = {
            let gyro = self.stabilizer.gyro.read();
            let quats = &gyro.quaternions;
            if quats.len() >= 2 {
                let first_us = *quats.keys().next().unwrap() as f64;
                let last_us = *quats.keys().next_back().unwrap() as f64;
                let span_s = (last_us - first_us) / 1_000_000.0;
                let rate = 20.0f64;
                let window_s = 0.25f64;
                let count = (span_s * rate).round().max(2.0) as usize;
                // Nearest sample: the source is far denser than the grid, so
                // interpolating adds nothing here.
                let at = |t_s: f64| {
                    let key = (first_us + t_s * 1_000_000.0) as i64;
                    quats.range(..=key).next_back().or_else(|| quats.range(key..).next()).map(|(_, q)| *q)
                };
                let values: Vec<f32> = (0..count)
                    .map(|i| {
                        let t = i as f64 / rate;
                        match (at(t), at(t + window_s)) {
                            (Some(a), Some(b)) => ((a.inverse() * b).angle().to_degrees() / window_s) as f32,
                            _ => 0.0,
                        }
                    })
                    .collect();
                // The grid does not start at zero: the first quaternion of a
                // clip can be seconds in, so its instant has to travel with the
                // curve. Without it an index was read as if it were a timestamp
                // and the lift-off came out ~2s early on a real clip.
                (values, rate as f32, first_us / 1_000_000.0)
            } else {
                (Vec::new(), 0.0, 0.0)
            }
        };

        // Not every camera provides raw gyroscope data. The DJI O4P, for example,
        // reports `contains_raw_gyro: false` and only provides already integrated
        // quaternions. In that case the angular velocity is derived from the
        // difference between consecutive orientations - which is exactly what the
        // gyro measures.
        if gyro_samples.len() < 2 {
            let gyro = self.stabilizer.gyro.read();
            let quats = &gyro.quaternions;
            if quats.len() >= 2 {
                gyro_samples = quats
                    .iter()
                    .zip(quats.iter().skip(1))
                    .filter_map(|((t0, q0), (t1, q1))| {
                        let dt = (*t1 - *t0) as f64 / 1_000_000.0; // us -> s
                        if dt <= 0.0 {
                            return None;
                        }
                        // The relative rotation between the two orientations,
                        // converted to an axis-angle vector and divided by time,
                        // gives the angular velocity in rad/s.
                        let delta = q0.inverse() * q1;
                        let v = delta.scaled_axis() / dt;
                        Some((*t1 as f64 / 1000.0, [v[0], v[1], v[2]]))
                    })
                    .collect();

                ::log::info!(
                    "Audio auto-sync: no raw gyroscope; angular velocity derived from {} quaternions",
                    quats.len()
                );
            }
        }

        if gyro_samples.len() < 2 {
            ::log::warn!("Audio auto-sync: no gyroscope data available (neither raw nor quaternions)");
            self.external_audio_synced(QString::default());
            return;
        }

        // Whether the motion signal carries real high-frequency content, which is
        // NOT the same as how densely it is sampled. Gyroflow interpolates
        // quaternions up to the IMU's nominal rate, so a DJI O4P clip arrives as
        // ~96000 samples spanning 48s - 2000 Hz by density - while the underlying
        // orientations come at ~2 Hz. Interpolation cannot create the blade
        // vibration that is not there, so deciding by sample density picks the
        // blade-band method for a signal that cannot contain the band, and the
        // correlator ends up aligning noise (seen as a very low confidence).
        let derived_from_quats = raw_gyro_count < 2;

        let finished = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, res: Option<(f64, f64, bool)>| {
            this.external_audio_syncing = false;
            this.external_audio_syncing_changed();

            match res {
                Some((offset_seconds, confidence, use_onset)) => {
                    // The computed value is only the starting point: the user can
                    // still adjust it on the slider.
                    if let Some(track) = &mut this.external_audio {
                        track.offset_seconds = offset_seconds;
                    }
                    this.external_audio_synced(QString::from(serde_json::json!({
                        "offset_seconds": offset_seconds,
                        "confidence": confidence,
                        // The UI reports which method was used: with cameras that
                        // only give quaternions the alignment is by start of
                        // movement, which is less accurate than the blade band.
                        "method": if use_onset { "onset" } else { "blade_band" },
                    }).to_string()));
                }
                None => this.external_audio_synced(QString::default()),
            }
        });

        self.external_audio_syncing = true;
        self.external_audio_syncing_changed();

        // The STFT runs over the whole track: seconds of work, which would freeze
        // the window if done here.
        std::thread::spawn(move || {
            finished(Self::compute_audio_sync(&mono, sample_rate, &gyro_samples, derived_from_quats, &angular_speed, speed_rate, speed_start_s, video_duration_s, &params));
        });
    }

    /// Correlates the audio against the motion data. Pure computation, off the UI
    /// thread; returns `(offset_seconds, confidence, used_onset_method)`.
    ///
    /// `derived_from_quats` says the motion came from integrated orientations
    /// rather than a real gyroscope, which decides the method - see the comment
    /// at `use_onset` below.
    fn compute_audio_sync(mono: &[f32], sample_rate: u32, gyro_samples: &[(f64, [f64; 3])], derived_from_quats: bool, angular_speed: &[f32], speed_rate: f32, speed_start_s: f64, video_duration_s: f64, params: &fpvflow_core::audio::features::FeatureParams) -> Option<(f64, f64, bool)> {
        use fpvflow_core::audio::features::{audio_envelope, gyro_envelope};
        use fpvflow_core::audio::sync::cross_correlate;

        let (audio_env, env_rate) = audio_envelope(mono, sample_rate, params);
        if audio_env.is_empty() || env_rate <= 0.0 {
            return None;
        }

        // Actual rate at which the camera provides the motion data.
        let gyro_rate = {
            let span_s = (gyro_samples[gyro_samples.len() - 1].0 - gyro_samples[0].0) / 1000.0;
            if span_s > 0.0 { gyro_samples.len() as f64 / span_s } else { 0.0 }
        };

        // The blade band starts at ~150 Hz; by Nyquist, the gyro must sample above
        // 300 Hz to see it. Below that - the case of cameras that only provide
        // integrated quaternions, like the DJI O4P - the vibration is not present
        // in the signal, and correlating it would be comparing noise. In those
        // cases we align by START OF MOVEMENT: the takeoff appears as an energy
        // jump in both the gyro and the audio.
        const MIN_GYRO_RATE_FOR_BLADE_BAND: f64 = 300.0;
        // `derived_from_quats` alone rules the blade band out, regardless of the
        // measured rate: those samples are interpolated up to the IMU's nominal
        // rate (a DJI O4P clip measures ~2000 Hz here while the real
        // orientations arrive at ~2 Hz), and interpolation cannot put back a
        // vibration the data never had. Checking only the rate made this case
        // take the blade band and correlate noise, landing ~2.3s off.
        let use_onset = derived_from_quats || gyro_rate < MIN_GYRO_RATE_FOR_BLADE_BAND;

        let (result, method) = if use_onset {
            use fpvflow_core::audio::features::{audio_energy_envelope, gyro_motion_envelope, onset_strength};

            // Low enough for the few motion points to fill the grid, and high
            // enough to give useful precision.
            let onset_rate = 20.0f32;

            let (audio_energy, actual_rate) = audio_energy_envelope(mono, sample_rate, onset_rate);
            let motion = gyro_motion_envelope(gyro_samples, actual_rate.max(1.0));

            if audio_energy.is_empty() || motion.is_empty() {
                ::log::warn!("Audio auto-sync: empty motion envelopes");
                return None;
            }

            // First try to match the take-off directly: find when the propellers
            // spin up in the audio and when the drone starts moving in the gyro,
            // and the offset is the distance between the two.
            //
            // This beats correlating the whole clip whenever the recording has
            // life around it. Correlation weighs every moment equally, so on a
            // track with a crowd and music the loudest events dominate and drag
            // the alignment - on a real 185s clip that put the answer 103s off.
            // The take-off is a single unambiguous instant that both signals
            // witness, so pinning it is far more robust than matching shapes.
            // Lift-off is the first time the angular speed leaves the ground
            // floor for good; `sync::lift_off` has the rule and what did not
            // work before it.
            let gyro_start = if angular_speed.len() > 40 && speed_rate > 0.0 {
                fpvflow_core::audio::sync::lift_off(angular_speed, speed_rate)
                    .map(|i| (i, speed_rate))
            } else {
                None
            };

            // The arming beep, when the microphone caught it, beats everything
            // below. With a camera that records from arm to disarm, the first
            // frame comes ARM_TO_RECORDING_S after the beep and the last one
            // DISARM_TO_RECORDING_END_S after the propellers stop - two sharp
            // marks that put the offset within ~0.1s on the reference clips.
            // The take-off pairing below is off by 1.5s or more, and sometimes
            // by 7s or 16s, because the orientation reaches us at ~2 Hz and a
            // straight climb barely rotates the aircraft.
            //
            // Recording on arm is a setting, not a rule: a recording started by
            // hand has no relation to the beep. The propellers stopping exactly
            // where such a recording would end is what confirms it - the gyro is
            // not reliable enough to.
            use fpvflow_core::audio::takeoff::{ARM_TO_RECORDING_S, DISARM_TO_RECORDING_END_S};
            let beep = fpvflow_core::audio::takeoff::detect_arming_beep(mono, sample_rate);
            if let Some(beep) = beep {
                let on_arm = beep.start_seconds + ARM_TO_RECORDING_S;
                let expected_stop = on_arm + video_duration_s - DISARM_TO_RECORDING_END_S;
                let stop = if video_duration_s > 0.0 {
                    fpvflow_core::audio::takeoff::detect_props_stop_near(mono, sample_rate, expected_stop)
                } else {
                    None
                };
                // The last stop of the propellers after the beep, the disarm -
                // when it stands out from the background.
                let final_stop = if video_duration_s > 0.0 {
                    fpvflow_core::audio::takeoff::detect_final_props_stop(mono, sample_rate, beep.end_seconds)
                } else {
                    None
                };
                // The two ends must also agree with each other: on the reference
                // clips they did within 0.44s, while a stop found in the search
                // window by chance does not have to. Nor may that stop be another
                // one than the disarm: in 0082, started by hand, a 18 dB dip of
                // the ambient noise sat right where an on-arm recording would end.
                const ENDS_AGREEMENT_S: f64 = 1.0;
                let stop = stop.filter(|s| final_stop.map_or(true, |f| (f - s).abs() <= ENDS_AGREEMENT_S));
                let on_disarm = stop.map(|s| s + DISARM_TO_RECORDING_END_S - video_duration_s);
                if let (Some(stop), Some(on_disarm)) = (stop, on_disarm.filter(|d| (d - on_arm).abs() <= ENDS_AGREEMENT_S)) {
                    // Each end alone was within 0.25s on the reference clips;
                    // their mean, within 0.1s.
                    let offset = (on_arm + on_disarm) / 2.0;
                    ::log::info!(
                        "Audio auto-sync [arm to disarm]: beep at {:.2}s ({:.0} Hz) -> {:.3}s, propellers stop at {:.2}s -> {:.3}s, offset {:.3}s",
                        beep.start_seconds, beep.freq_hz, on_arm, stop, on_disarm, offset
                    );
                    return Some((offset, 0.95, true));
                }
                // Not recorded from arm, so started by hand. The aircraft was
                // then carried into place, set down, and armed while resting on
                // the ground: the lift-off is the end of that rest, and the beep
                // falls inside it. Of the rests followed by a lift-off, the
                // longest one holding the beep - a pause while carrying can hold
                // it too, under a wrong offset, but is shorter. Within 0.15-1.15s
                // on five clips started by hand.
                let after_arming = fpvflow_core::audio::takeoff::detect_after_arming(mono, sample_rate, &beep);
                let on_rest = after_arming.and_then(|t| {
                    let at = |i: usize| speed_start_s + i as f64 / speed_rate as f64;
                    fpvflow_core::audio::sync::lift_offs_after_rest(angular_speed, speed_rate)
                        .into_iter()
                        .map(|(rest, lift)| (at(rest), at(lift), t - at(lift)))
                        .filter(|&(rest, lift, offset)| (rest..=lift).contains(&(beep.start_seconds - offset)))
                        .max_by(|a, b| (a.1 - a.0).total_cmp(&(b.1 - b.0)))
                        .map(|(rest, lift, offset)| (t, rest, lift, offset))
                });
                // Such a recording often still stops on disarm, so the end can
                // anchor it too: the last stop of the propellers, after the beep.
                // It holds only if the beep then falls inside the recording, and
                // if the rest agrees - in 0085 the recording was stopped by hand
                // 5s before the disarm, and only the rest told.
                const REST_AGREEMENT_S: f64 = 1.5;
                if let Some(final_stop) = final_stop {
                    let on_disarm = final_stop + DISARM_TO_RECORDING_END_S - video_duration_s;
                    let beep_in_video = beep.start_seconds - on_disarm;
                    let agrees = on_rest.map_or(true, |(_, _, _, offset)| (offset - on_disarm).abs() <= REST_AGREEMENT_S);
                    if beep_in_video >= 0.0 && beep_in_video < video_duration_s && agrees {
                        ::log::info!(
                            "Audio auto-sync [disarm]: recording not started on arm (beep at {:.2}s, its end expected near {:.2}s); propellers stop at {:.2}s -> offset {:.3}s, arming {:.2}s into the video (rest: {:?})",
                            beep.start_seconds, expected_stop, final_stop, on_disarm, beep_in_video, on_rest.map(|r| r.3)
                        );
                        // Lower than both ends: one end only, and a recording
                        // also stopped by hand would put it off unnoticed.
                        return Some((on_disarm, 0.7, true));
                    }
                }
                if let Some((t, rest, lift, offset)) = on_rest {
                    ::log::info!(
                        "Audio auto-sync [rest]: beep at {:.2}s, take-off (audio) at {:.2}s; at rest (gyro) from {:.2}s, lift-off at {:.2}s -> offset {:.3}s (last stop: {:?})",
                        beep.start_seconds, t, rest, lift, offset, final_stop
                    );
                    return Some((offset, 0.6, true));
                }
                ::log::info!(
                    "Audio auto-sync: arming beep at {:.2}s, but the recording neither starts on arm nor ends on disarm (stop near {:.2}s: {:?}, last stop: {:?}) - matching the take-off instead",
                    beep.start_seconds, expected_stop, stop, final_stop
                );
            }

            // After the beep when there is one: the beep and the idle spin that
            // follows it are what the plain search used to take for the take-off.
            let takeoff: Option<(f64, f32, String)> = match &beep {
                Some(b) => fpvflow_core::audio::takeoff::detect_after_arming(mono, sample_rate, b)
                    .map(|t| (t, 0.5, "after the arming beep".to_string())),
                None => fpvflow_core::audio::takeoff::detect(mono, sample_rate).map(|t| (
                    t.time_seconds,
                    // Halved on purpose: the audio side is accurate to a fraction
                    // of a second, but the pairing below is approximate, so high
                    // confidence would overstate what this offset is worth.
                    (t.sustain / (fpvflow_core::audio::takeoff::MIN_SUSTAIN * 4.0)).clamp(0.0, 1.0),
                    format!("band {:.0} Hz, sustain {:.1}x", t.band_lo_hz, t.sustain),
                )),
            };

            if let (Some((t, confidence, how)), Some((g, g_rate))) = (&takeoff, gyro_start) {
                let gyro_start_s = speed_start_s + g as f64 / g_rate as f64;
                // `t_audio = t_video + offset`. Note the two instants are close
                // but NOT identical: the audio marks the propellers speeding up,
                // while the gyro only reacts once the aircraft rotates, which can
                // be seconds later. The result is therefore a good starting point
                // rather than a final answer.
                let offset = t - gyro_start_s;
                ::log::info!(
                    "Audio auto-sync [take-off]: audio at {:.2}s ({}), lift-off (gyro) at {:.2}s -> offset {:.3}s",
                    t, how, gyro_start_s, offset
                );
                return Some((offset, *confidence as f64, true));
            }

            // No clear take-off in one of the two signals: fall back to matching
            // the overall shapes, which is weaker but always produces something.
            ::log::info!("Audio auto-sync: no clear take-off (audio: {}, lift-off: {}), falling back to correlation",
                takeoff.is_some(), gyro_start.is_some());

            let audio_onset = onset_strength(&audio_energy);
            let gyro_onset = onset_strength(&motion);

            (cross_correlate(&audio_onset, &gyro_onset, actual_rate), "start of movement")
        } else {
            let gyro_env = gyro_envelope(gyro_samples, env_rate, params);
            if gyro_env.is_empty() {
                return None;
            }
            (cross_correlate(&audio_env, &gyro_env, env_rate), "blade band")
        };

        // The source is logged next to the rate on purpose: for interpolated
        // quaternions the two disagree wildly, and printing only the rate is what
        // hid this bug - the line read "2000 Hz" for a ~2 Hz signal.
        ::log::info!(
            "Audio auto-sync [{}]: offset={:.3}s, confidence={:.3} ({} at {:.1} Hz, {} samples)",
            method, result.offset_seconds, result.confidence,
            if derived_from_quats { "interpolated quaternions" } else { "raw gyro" },
            gyro_rate, gyro_samples.len()
        );
        // A weak peak means the correlator found no clear alignment; the offset
        // is then close to a guess, and the user should check it by hand.
        if result.confidence < 0.5 {
            ::log::warn!("Audio auto-sync: low confidence ({:.3}) - verify the offset manually", result.confidence);
        }

        Some((result.offset_seconds, result.confidence as f64, use_onset))
    }
    /// Enables or disables format preservation.
    ///
    /// Turning it off is an explicit choice by the user, aware of the loss - it
    /// must never happen automatically.
    fn set_external_audio_preserve_format(&mut self, preserve: bool) {
        if let Some(track) = &mut self.external_audio {
            track.preserve_original_format = preserve;
        }
        self.external_audio_changed();
    }

    /// Reports how the audio will come out with the chosen output extension.
    ///
    /// Returns JSON for the UI to build the preservation badge and, on conflict,
    /// offer switching the container before the export starts.
    fn prepare_external_audio_preview(&mut self) {
        if self.external_audio_preparing { return; }

        let Some(track) = &self.external_audio else {
            self.external_audio_preview_ready(QString::default(), false);
            return;
        };

        // The preview covers the video timeline, so the file lines up with what
        // the player is showing.
        let duration_s = self.stabilizer.params.read().get_scaled_duration_ms() / 1000.0;
        if duration_s <= 0.0 {
            self.external_audio_preview_ready(QString::default(), false);
            return;
        }

        // One file per session, overwritten whenever the offset changes: a single
        // path means the player is never left holding a stale file.
        let path = std::env::temp_dir().join("gyroflow_external_audio_preview.wav");
        // path_to_url handles what a plain format! does not: a Windows path needs
        // the drive letter after three slashes (file:///C:/...), otherwise it
        // lands in the host part of the url, and its spaces have to be encoded.
        let url = QString::from(filesystem::path_to_url(&path.to_string_lossy()));

        // Nothing to do when the file on disk already matches the current offset.
        if self.external_audio_preview_offset == Some(track.offset_seconds) && path.exists() {
            self.external_audio_preview_ready(url, false);
            return;
        }

        let offset = track.offset_seconds;
        let track = track.clone();

        let finished = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, ok: bool| {
            this.external_audio_preparing = false;
            this.external_audio_preparing_changed();
            if ok {
                this.external_audio_preview_offset = Some(offset);
                this.external_audio_preview_ready(url.clone(), true);
            } else {
                this.external_audio_preview_offset = None;
                this.external_audio_preview_ready(QString::default(), false);
            }
        });

        self.external_audio_preparing = true;
        self.external_audio_preparing_changed();

        // Writing the whole track takes long enough to be noticed on a long clip.
        std::thread::spawn(move || {
            let ok = match fpvflow_core::audio::export::write_preview_wav(&track, duration_s, &path) {
                Ok(()) => true,
                Err(e) => {
                    ::log::error!("Failed to write the audio preview file: {e}");
                    false
                }
            };
            finished(ok);
        });
    }
    fn get_external_audio_recommended_codec(&self) -> QString {
        match &self.external_audio {
            // Turning preservation off means the user accepted the loss, so the
            // recommendation becomes the compact codec instead of the one that
            // would keep the source bit for bit.
            Some(track) if !track.preserve_original_format => QString::from("AAC"),
            Some(track) => QString::from(fpvflow_core::audio::export::recommended_codec(track.source_format)),
            None => QString::default(),
        }
    }

    fn get_external_audio_format_status(&self, extension: QString) -> QString {
        use fpvflow_core::audio::export::{check_format_compatibility, FormatCompatibility};

        let Some(track) = &self.external_audio else {
            return QString::default();
        };

        let result = check_format_compatibility(
            track.source_format,
            &extension.to_string(),
            track.preserve_original_format,
        );

        let json = match result {
            FormatCompatibility::Preserved { codec } => serde_json::json!({
                "status": "preserved",
                "codec": codec,
                "source_format": track.source_format.key(),
            }),
            FormatCompatibility::ContainerMismatch { wanted_codec, extension, suggested_extension } => {
                serde_json::json!({
                    "status": "mismatch",
                    "codec": wanted_codec,
                    "source_format": track.source_format.key(),
                    "extension": extension,
                    "suggested_extension": suggested_extension,
                })
            }
            FormatCompatibility::DowngradeAccepted { codec } => serde_json::json!({
                "status": "downgrade",
                "codec": codec,
                "source_format": track.source_format.key(),
            }),
        };

        QString::from(json.to_string())
    }

    /// Stores the offset adjusted by the user.
    ///
    /// The waveform lane gets the same value directly from QML (to redraw without
    /// intermediaries); the value is kept here because it is the controller's
    /// `AudioTrack` that the export reads from.
    fn set_external_audio_offset(&mut self, offset_seconds: f64) {
        if let Some(track) = &mut self.external_audio {
            track.offset_seconds = offset_seconds;
        }
    }

    fn get_org_duration_ms   (&self) -> f64 { self.stabilizer.params.read().duration_ms }
    fn get_scaled_duration_ms(&self) -> f64 { self.stabilizer.params.read().get_scaled_duration_ms() }
    fn get_scaled_fps        (&self) -> f64 { self.stabilizer.params.read().get_scaled_fps() }
    fn get_scaling_ratio     (&self) -> f64 { self.stabilizer.get_scaling_ratio() }
    fn get_min_fov           (&self) -> f64 { self.stabilizer.get_min_fov() }
    fn get_manual_zoom_missed(&self) -> f64 { self.stabilizer.manual_zoom_missed().unwrap_or(0.0) }
    fn get_fixed_zoom        (&self) -> bool { self.stabilizer.params.read().fixed_zoom }
    fn get_zoom_limit_whole_clip(&self) -> bool { self.stabilizer.params.read().zoom_limit_whole_clip }
    fn set_video_created_at  (&self, timestamp: u64) { self.stabilizer.params.write().video_created_at = if timestamp > 0 { Some(timestamp) } else { None }; }

    fn set_trim_ranges(&self, ranges: QString) {
        let ranges = ranges.to_string()
            .split(';')
            .filter_map(|x| { let mut x = x.split(':'); Some((x.next()?.parse::<f64>().ok()?, x.next()?.parse::<f64>().ok()?)) })
            .collect::<Vec<(f64, f64)>>();
        self.stabilizer.set_trim_ranges(ranges);
        self.request_recompute();
        self.chart_data_changed();
    }

    fn offset_at_video_timestamp(&self, timestamp_us: i64) -> f64 {
        self.stabilizer.offset_at_video_timestamp(timestamp_us)
    }
    fn quats_at_timestamp(&self, timestamp_us: i64) -> QVariantList {
        let gyro = self.stabilizer.gyro.read();
        let ts = timestamp_us as f64 / 1000.0 - gyro.offset_at_video_timestamp(timestamp_us as f64 / 1000.0);
        let sq = gyro.smoothed_quat_at_timestamp(ts);
        let q = gyro.org_quat_at_timestamp(ts);
        QVariantList::from_iter(&[q.w, q.i, q.j, q.k, sq.w, sq.i, sq.j, sq.k]) // scalar first
    }
    fn mesh_at_frame(&self, frame: usize) -> QVariantList {
        let gyro = self.stabilizer.gyro.read();
        let file_metadata = gyro.file_metadata.read();
        QVariantList::from_iter(file_metadata.mesh_correction.kernel_buffer(frame).iter())
    }
    fn get_turn_speed(&self, timestamp_ms: f64) -> f64 {
        let params = self.stabilizer.params.read();
        let fps = params.fps;
        let frame_duration_ms = 1000.0 / fps;
        let lookback_ms = 60.0 * frame_duration_ms;
        if timestamp_ms < lookback_ms {
            return f64::NAN;
        }
        let current_timestamp_ms = timestamp_ms;
        let past_timestamp_ms = timestamp_ms - lookback_ms;
        let gyro = self.stabilizer.gyro.read();
        let quat_org_current = gyro.org_quat_at_timestamp(current_timestamp_ms);
        let quat_smooth_current = gyro.smoothed_quat_at_timestamp(current_timestamp_ms);
        let quat_org_past = gyro.org_quat_at_timestamp(past_timestamp_ms);
        let quat_smooth_past = gyro.smoothed_quat_at_timestamp(past_timestamp_ms);
        let quat_stab_current = (quat_smooth_current / quat_org_current).inverse();
        let quat_stab_past = (quat_smooth_past / quat_org_past).inverse();
        let euler_current = quat_stab_current.euler_angles();
        let euler_past = quat_stab_past.euler_angles();
        let roll_current = euler_current.2;
        let roll_past = euler_past.2;
        let mut angle_change_deg = (roll_current - roll_past).to_degrees();
        while angle_change_deg > 180.0 {
            angle_change_deg -= 360.0;
        }
        while angle_change_deg < -180.0 {
            angle_change_deg += 360.0;
        }
        let time_diff_s = lookback_ms / 1000.0;
        angle_change_deg / time_diff_s
    }
    fn get_x_angle(&self, timestamp_ms: f64) -> f64 {
        let gyro = self.stabilizer.gyro.read();
        let quat_org = gyro.org_quat_at_timestamp(timestamp_ms);
        let quat_smooth = gyro.smoothed_quat_at_timestamp(timestamp_ms);
        let quat_stab = (quat_smooth / quat_org).inverse();
        let euler = quat_stab.euler_angles();
        let roll = euler.2;
        roll.to_degrees()
    }
    fn set_lens_param(&self, param: QString, value: f64) {
        self.stabilizer.set_lens_param(param.to_string().as_str(), value);
        self.request_recompute();
    }

    fn check_updates(&self) {
        let update = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (version, changelog): (String, String)| {
            this.updates_available(QString::from(version), QString::from(changelog))
        });
        core::run_threaded(move || {
            // This fork's own releases, not the upstream ones. FPVFlow numbers
            // from 1.0.0 while Gyroflow is at 1.6.3, so checking upstream offered
            // an "update" to a different application on every launch.
            if let Ok(Ok(body)) = ureq::get("https://api.github.com/repos/rodrigosclosa/fpvflow/releases").call().map(|x| x.into_body().read_to_string()) {
                if let Ok(v) = serde_json::from_str(&body) as serde_json::Result<serde_json::Value> {
                    if let Some(v) = v.as_array() {
                        for itm in v {
                            if let Some(obj) = itm.as_object() {
                                let name = obj.get("name").and_then(|x| x.as_str());
                                let body = obj.get("body").and_then(|x| x.as_str());
                                let is_prerelease = obj.get("prerelease").and_then(|x| x.as_bool()).unwrap_or_default();
                                if is_prerelease { continue; }

                                if let Some(name) = name {
                                    ::log::info!("Latest version: {}, current version: {}", name, util::get_version());

                                    // The tag, not the title: releases are titled "FPVFlow v1.0.1",
                                    // which never parses, so no update was ever offered.
                                    let tag = obj.get("tag_name").and_then(|x| x.as_str()).unwrap_or(name);
                                    if let Ok(latest_version) = semver::Version::parse(tag.trim_start_matches('v')) {
                                        if let Ok(this_version) = semver::Version::parse(env!("CARGO_PKG_VERSION")) {
                                            if latest_version > this_version {
                                                update((name.to_owned(), body.unwrap_or_default().to_owned()));
                                            }
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    fn check_server_message(&self) {
        let show = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, json: String| {
            this.server_message(QString::from(json))
        });
        core::run_threaded(move || {
            let url = format!("https://api.gyroflow.xyz/message?version={}&os={}", env!("CARGO_PKG_VERSION"), std::env::consts::OS);
            let Ok(Ok(body)) = ureq::get(url).call().map(|x| x.into_body().read_to_string()) else { return; };
            let Ok(mut msg) = serde_json::from_str::<serde_json::Value>(&body) else { return; };
            if msg.get("type").and_then(|x| x.as_str()).is_none() { return; }

            // QML can't fetch https itself, so download the image here and only show the message once it's ready
            if let Some(image_url) = msg.get("image").and_then(|x| x.as_str()) {
                let Some(data_url) = util::download_as_data_url(image_url) else { return; };
                msg["image"] = data_url.into();
            }
            show(msg.to_string());
        });
    }

    pub fn init_calibrator(&self) {
        #[cfg(feature = "opencv")]
        {
            self.stabilizer.params.write().is_calibrator = true;
            let mut cal = LensCalibrator::new();
            cal.method = self.calibration_method.into();
            cal.model = self.calibration_model.into();
            *self.stabilizer.lens_calibrator.write() = Some(cal);
            let plain_3d = self.stabilizer.get_smoothing_algs().iter().position(|x| x == "Plain 3D").unwrap_or(3);
            self.stabilizer.set_smoothing_method(plain_3d);
            self.stabilizer.set_smoothing_param("time_constant", 2.0);
            self.stabilizer.set_max_zoom(0.0, 0);
            self.stabilizer.set_adaptive_zoom(0.0);
        }
    }

    fn start_autocalibrate(&mut self, max_points: usize, every_nth_frame: usize, iterations: usize, max_sharpness: f64, custom_timestamp_ms: f64, no_marker: bool) {
        #[cfg(feature = "opencv")]
        {
            rendering::clear_log();

            self.calib_in_progress = true;
            self.calib_in_progress_changed();
            self.calib_progress(0.0, 0.0, 0, 0, 0, 0.0);

            let stab = self.stabilizer.clone();

            let (fps, frame_count, trim_ranges_ms, trim_ratio, org_size, input_horizontal_stretch, input_vertical_stretch) = {
                let params = stab.params.read();
                let lens = stab.lens.read();
                let input_horizontal_stretch = if lens.input_horizontal_stretch > 0.01 { lens.input_horizontal_stretch } else { 1.0 };
                let input_vertical_stretch = if lens.input_vertical_stretch > 0.01 { lens.input_vertical_stretch } else { 1.0 };
                (params.fps, params.frame_count, params.trim_ranges.iter().map(|x| (x.0 * params.duration_ms, x.1 * params.duration_ms)).collect(), params.get_trim_ratio(), params.size, input_horizontal_stretch, input_vertical_stretch)
            };

            let is_forced = custom_timestamp_ms > -0.5;
            let ranges = if is_forced {
                vec![(custom_timestamp_ms - 1.0, custom_timestamp_ms + 1.0)]
            } else {
                trim_ranges_ms
            };

            let cal = stab.lens_calibrator.clone();
            if max_points > 0 {
                let mut lock = cal.write();
                let cal = lock.as_mut().unwrap();
                let saved: BTreeMap<i32, core::calibration::Detected> = {
                    let lock = cal.image_points.read();
                    cal.forced_frames.iter().filter_map(|f| Some((*f, lock.get(f)?.clone()))).collect()
                };
                *cal.image_points.write() = saved;
                cal.max_images = max_points;
                cal.iterations = iterations;
                cal.max_sharpness = max_sharpness;
            }

            let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (ready, total, good, rms, sharpness): (usize, usize, usize, f64, f64)| {
                this.calib_in_progress = ready < total;
                this.calib_in_progress_changed();
                this.calib_progress(ready as f64 / total as f64, rms, ready, total, good, sharpness);
                if rms > 0.0 {
                    this.update_calib_model();
                }
            });
            let err = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (msg, mut arg): (String, String)| {
                arg.push_str("\n\n");
                arg.push_str(&rendering::get_log());

                this.error(QString::from(msg), QString::from(arg), QString::default());

                this.calib_in_progress = false;
                this.calib_in_progress_changed();
            });

            self.cancel_flag.store(false, SeqCst);
            let cancel_flag = self.cancel_flag.clone();

            let total = ((frame_count as f64 * trim_ratio) / every_nth_frame as f64) as usize;
            let total_read = Arc::new(AtomicUsize::new(0));
            let processed = Arc::new(AtomicUsize::new(0));

            let processing_resolution = self.processing_resolution;

            let input_file = stab.input_file.read().clone();
            core::run_threaded(move || {

                let mut decoder_options = ffmpeg_next::Dictionary::new();
                if input_file.image_sequence_fps > 0.0 {
                    let fps = rendering::fps_to_rational(input_file.image_sequence_fps);
                    decoder_options.set("framerate", &format!("{}/{}", fps.numerator(), fps.denominator()));
                }
                if input_file.image_sequence_start > 0 {
                    decoder_options.set("start_number", &format!("{}", input_file.image_sequence_start));
                }
                if processing_resolution > 0 {
                    decoder_options.set("scale", &format!("{}x{}", (processing_resolution * 16) / 9, processing_resolution));
                }

                ::log::debug!("Decoder options: {:?}", decoder_options);
                let gpu_decoding = stab.gpu_decoding.load(SeqCst);
                match VideoProcessor::from_file(&input_file.url, gpu_decoding, 0, Some(decoder_options)) {
                    Ok(mut proc) => {
                        let progress = progress.clone();
                        let err2 = err.clone();
                        let cal = cal.clone();
                        let total_read = total_read.clone();
                        let processed = processed.clone();
                        let cancel_flag2 = cancel_flag.clone();

                        proc.on_frame(move |timestamp_us, input_frame, _output_frame, converter, _rate_control| {
                            let frame = core::frame_at_timestamp(timestamp_us as f64 / 1000.0, fps);

                            if is_forced && total_read.load(SeqCst) > 0 {
                                return Ok(());
                            }

                            if (frame % every_nth_frame as i32) == 0 {
                                let mut width = (input_frame.width() as f64 * input_horizontal_stretch).round() as u32;
                                let mut height = (input_frame.height() as f64 * input_vertical_stretch).round() as u32;
                                let org_size = ((org_size.0 as f64 * input_horizontal_stretch).round() as u32, (org_size.1 as f64 * input_vertical_stretch).round() as u32);
                                let mut pt_scale = 1.0;
                                if processing_resolution > 0 && height > processing_resolution as u32 {
                                    pt_scale = height as f32 / processing_resolution as f32;
                                    width = (width as f32 / pt_scale).round() as u32;
                                    height = (height as f32 / pt_scale).round() as u32;
                                }
                                match converter.scale(input_frame, ffmpeg_next::format::Pixel::GRAY8, width, height) {
                                    Ok(mut small_frame) => {
                                        let (width, height, stride, pixels) = (small_frame.plane_width(0), small_frame.plane_height(0), small_frame.stride(0), small_frame.data_mut(0));

                                        total_read.fetch_add(1, SeqCst);
                                        let mut lock = cal.write();
                                        let cal = lock.as_mut().unwrap();
                                        if is_forced {
                                            cal.forced_frames.insert(frame);
                                        }
                                        cal.no_marker = no_marker;

                                        let (w, h) = org_size;
                                        if w > 0 && h > 0 {
                                            pt_scale = h as f32 / height as f32;
                                        }
                                        cal.feed_frame(timestamp_us, frame, (width, height), org_size, stride, pt_scale, pixels, cancel_flag2.clone(), total, processed.clone(), progress.clone());
                                    },
                                    Err(e) => {
                                        err2(("An error occurred: %1".to_string(), e.to_string()))
                                    }
                                }
                            }
                            Ok(())
                        });
                        if let Err(e) = proc.start_decoder_only(ranges, cancel_flag.clone()) {
                            err(("An error occurred: %1".to_string(), e.to_string()));
                        }
                    }
                    Err(error) => {
                        err(("An error occurred: %1".to_string(), error.to_string()));
                    }
                }
                while processed.load(SeqCst) < total_read.load(SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }

                match LensCalibrator::calibrate_shared(&cal, is_forced, false) {
                    Some(Ok(fit)) => Self::show_calibration(&stab, &fit),
                    Some(Err(e)) => err(("An error occurred: %1".to_string(), format!("{:?}", e))),
                    None => { }
                }
                let (rms, good, sharpness) = Self::calibration_summary(&stab);
                progress((total, total, good, rms, sharpness));
            });
        }
    }

    fn update_calib_model(&mut self) {
        #[cfg(feature = "opencv")]
        {
            let cal = self.stabilizer.lens_calibrator.clone();

            let used_points = cal.read().as_ref().map(|x| x.used_points.clone()).unwrap_or_default();

            self.calib_model = RefCell::new(used_points.values().map(|v| CalibrationItem {
                timestamp_us: v.timestamp_us,
                sharpness: v.avg_sharpness,
                is_forced: v.is_forced
            }).collect());

            util::qt_queued_callback(QPointer::from(self as &Self), |this, _| {
                this.calib_model_updated();
            })(());
        }
    }

    fn add_calibration_point(&mut self, timestamp_us: i64, no_marker: bool) {
        // One calibration at a time: the end of this one would tell the UI the running one is done
        if self.calib_in_progress { return; }
        self.start_autocalibrate(0, 1, 1, 1000.0, timestamp_us as f64 / 1000.0, no_marker);
    }
    fn remove_calibration_point(&mut self, timestamp_us: i64) {
        #[cfg(feature = "opencv")]
        {
            if self.calib_in_progress { return; }
            {
                let mut lock = self.stabilizer.lens_calibrator.write();
                let Some(cal) = lock.as_mut() else { return; };
                if let Some(f) = cal.used_points.iter().find(|x| x.1.timestamp_us == timestamp_us).map(|x| *x.0) {
                    cal.forced_frames.remove(&f);
                    cal.used_points.remove(&f);
                }
            }
            self.refit_calibration(true, false);
        }
    }

    fn set_calibration_method(&mut self, v: i32) {
        self.calibration_method = v;
        self.apply_calibration_choice();
    }
    fn set_calibration_model(&mut self, v: i32) {
        self.calibration_model = v;
        self.apply_calibration_choice();
    }
    /// Puts the method and the model chosen into the calibrator
    fn apply_calibration_choice(&mut self) {
        #[cfg(feature = "opencv")]
        {
            let method = core::calibration::CalibrationMethod::from(self.calibration_method);
            let model = core::calibration::CalibrationModel::from(self.calibration_model);
            let refit = match self.stabilizer.lens_calibrator.write().as_mut() {
                Some(cal) => {
                    let changed = cal.method != method || cal.model != model;
                    cal.method = method;
                    cal.model = model;
                    changed && !cal.image_points.read().is_empty()
                }
                None => false
            };
            // The boards are already found: fit them again with the new choice, without reading the video again.
            // A calibration still running picks it up when it gets to the fit (the panel is disabled until then)
            if refit && !self.calib_in_progress {
                self.refit_calibration(false, true);
            }
        }
    }

    /// Fits the lens again on the boards already found, the way the end of `start_autocalibrate` does: all of them
    /// after the method or the model changed, where a failed fit clears the one before (`clear_on_failure`) rather
    /// than leaving it under the new choice, or the ones in use after one was removed
    #[cfg(feature = "opencv")]
    fn refit_calibration(&mut self, only_used: bool, clear_on_failure: bool) {
        self.calib_in_progress = true;
        self.calib_in_progress_changed();

        let done = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (rms, good, sharpness, cleared): (f64, usize, f64, bool)| {
            // No fit, so no lens either
            if cleared { this.reset_lens_profile(); }
            this.calib_in_progress = false;
            this.calib_in_progress_changed();
            this.calib_progress(1.0, rms, good, good, good, sharpness);
            this.update_calib_model();
        });
        let err = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (msg, arg): (String, String)| {
            this.error(QString::from(msg), QString::from(arg), QString::default());
        });

        let stab = self.stabilizer.clone();
        core::run_threaded(move || {
            let result = LensCalibrator::calibrate_shared(&stab.lens_calibrator, only_used, clear_on_failure);
            match &result {
                Some(Ok(fit)) => Self::show_calibration(&stab, fit),
                Some(Err(e)) => err(("An error occurred: %1".to_string(), format!("{:?}", e))),
                None => { }
            }
            let (rms, good, sharpness) = Self::calibration_summary(&stab);
            done((rms, good, sharpness, clear_on_failure && matches!(result, Some(Err(_)))));
        });
    }
    /// The lens of a fit for the preview, unless it's too far off to be worth showing
    #[cfg(feature = "opencv")]
    fn show_calibration(stab: &StabilizationManager, cal: &LensCalibrator) {
        if cal.rms < 100.0 {
            stab.lens.write().set_from_calibrator(cal);
        }
        ::log::debug!("rms: {}, used_frames: {:?}, camera_matrix: {}, coefficients: {:?}", cal.rms, cal.used_points.keys(), cal.k, cal.d);
    }
    /// The calibrator's rms, its number of good frames and their average sharpness, for `calib_progress`
    #[cfg(feature = "opencv")]
    fn calibration_summary(stab: &StabilizationManager) -> (f64, usize, f64) {
        stab.lens_calibrator.read().as_ref().map(|cal| {
            let good = cal.image_points.read().len();
            (cal.rms, good, *cal.sum_sharpness.read() / good.max(1) as f64)
        }).unwrap_or_default()
    }

    /// The lens of the chessboard calibration, into the profile being exported
    #[cfg_attr(not(feature = "opencv"), allow(unused_variables))]
    fn fill_profile_from_calibrator(&self, profile: &mut core::lens_profile::LensProfile) {
        #[cfg(feature = "opencv")]
        if let Some(ref cal) = *self.stabilizer.lens_calibrator.read() {
            profile.set_from_calibrator(cal);
        }
    }

    fn export_lens_profile_filename(&self, info: QJsonObject) -> QString {
        let info_json = info.to_json().to_string();

        if let Ok(mut profile) = core::lens_profile::LensProfile::from_json(&info_json) {
            self.fill_profile_from_calibrator(&mut profile);
            let name = profile.get_name()
                .replace([':', '|', '*', ':'], "_")
                .replace(['<', '"', '>', '/', '\\'], "");
            return QString::from(format!("{}.json", name));
        }
        QString::default()
    }

    fn export_lens_profile(&mut self, url: QUrl, info: QJsonObject, upload: bool) -> bool {
        let url = util::qurl_to_encoded(url);
        let info_json = info.to_json().to_string();

        match core::lens_profile::LensProfile::from_json(&info_json) {
            Ok(mut profile) => {
                self.fill_profile_from_calibrator(&mut profile);

                match profile.save_to_file(&url) {
                    Ok(json) => {
                        ::log::debug!("Lens profile json: {}", json);
                        if upload {
                            core::run_threaded(move || {
                                if let Ok(Ok(body)) = ureq::post("https://api.gyroflow.xyz/upload_profile").header("Content-Type", "application/json; charset=utf-8").send(&json).map(|x| x.into_body().read_to_string()) {
                                    ::log::debug!("Lens profile uploaded: {}", body.as_str());
                                }
                            });
                        }
                        true
                    }
                    Err(e) => { self.error(QString::from("An error occurred: %1"), QString::from(format!("{:?}", e)), QString::default()); false }
                }
            },
            Err(e) => { self.error(QString::from("An error occurred: %1"), QString::from(format!("{:?}", e)), QString::default()); false }
        }
    }

    fn load_profiles(&self, reload_from_disk: bool) {
        let loaded = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, _: ()| {
            this.all_profiles_loaded();
        });
        let db = self.stabilizer.lens_profile_db.clone();
        core::run_threaded(move || {
            if reload_from_disk {
                let mut new_db = core::lens_profile_database::LensProfileDatabase::default();
                new_db.load_all();
                // Important! Disable `fetch_profiles_from_github` before running these functions
                // new_db.list_all_metadata();
                // new_db.process_adjusted_metadata();

                db.write().set_from_db(new_db);
            }

            db.write().prepare_list_for_ui();

            loaded(());
        });
    }

    fn search_lens_profile(&self, text: QString, favorites: QVariantList, aspect_ratio: i32, aspect_ratio_swapped: i32) {
        let finished = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, profiles: QVariantList| {
            this.search_lens_profile_finished(profiles);
        });
        let db = self.stabilizer.lens_profile_db.clone();
        let text = text.to_string();
        let favorites = HashSet::<String>::from_iter(favorites.into_iter().map(|x| x.to_qbytearray().to_string()));
        core::run_threaded(move || {
            let profiles = db.read().search(&text, &favorites, aspect_ratio, aspect_ratio_swapped).into_iter().map(|(name, file, crc, official, rating, aspect_ratio, _author)| {
                let mut list = QVariantList::from_iter([
                    QString::from(name),
                    QString::from(file),
                    QString::from(crc)
                ].into_iter());
                list.push(official.into());
                list.push(rating.into());
                list.push(aspect_ratio.into());
                list
            }).collect();

            finished(profiles);
        });
    }

    #[allow(unreachable_code)]
    fn fetch_profiles_from_github(&self) {
        use crate::core::lens_profile_database::LensProfileDatabase;

        if LensProfileDatabase::get_path().join("noupdate").exists() {
            ::log::info!("Skipping lens profile updates.");
            return;
        }

        let update = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, _| {
            this.lens_profiles_updated(true);
        });

        let current_version = self.stabilizer.lens_profile_db.read().version;

        let db_path = LensProfileDatabase::get_path().join("profiles.cbor.gz");
        if db_path.exists() || fpvflow_core::settings::data_dir().join("lens_profiles").exists() {
            core::run_threaded(move || {
                if let Ok(Ok(body)) = ureq::get("https://api.github.com/repos/gyroflow/lens_profiles/releases").call().map(|x| x.into_body().read_to_string()) {
                    (|| -> Option<()> {
                        let v: Vec<serde_json::Value> = serde_json::from_str(&body).ok()?;
                        if let Some(obj) = v.first() {
                            let obj = obj.as_object()?;
                            if let Ok(tag) = obj.get("tag_name")?.as_str()?.trim_start_matches("v").parse::<u32>() {
                                if tag > current_version {
                                    ::log::info!("Updating lens profile database from v{current_version} to v{tag}.");
                                    if let Some(download_url) = obj["assets"][0]["browser_download_url"].as_str() {
                                        if let Ok(mut content) = ureq::get(download_url).call().map(|x| x.into_body().into_reader()) {
                                            let mut updated = false;
                                            if db_path.exists() {
                                                if let Ok(mut file) = std::fs::File::create(&db_path) {
                                                    if std::io::copy(&mut content, &mut file).is_ok() {
                                                        updated = true;
                                                        update(());
                                                    }
                                                }
                                            }
                                            if !updated {
                                                if let Ok(mut file) = std::fs::File::create(fpvflow_core::settings::data_dir().join("lens_profiles").join("profiles.cbor.gz")) {
                                                    if std::io::copy(&mut content, &mut file).is_ok() {
                                                        update(());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(())
                    }());
                }
            });
        }
    }

    fn rate_profile(&self, name: QString, json: QString, checksum: QString, is_good: bool) {
        core::run_threaded(move || {
            let mut url = url::Url::parse(&format!("https://api.gyroflow.xyz/rate?good={}&checksum={}", is_good, checksum)).unwrap();
            url.query_pairs_mut().append_pair("filename", &name.to_string());

            if let Ok(Ok(body)) = ureq::post(url.to_string()).header("Content-Type", "application/json; charset=utf-8").send(&json.to_string()).map(|x| x.into_body().read_to_string()) {
                ::log::debug!("Lens profile rated: {}", body.as_str());
            }
        });
    }
    fn request_profile_ratings(&self) {
        let update = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, _| {
            this.lens_profiles_updated(false);
        });
        let db = self.stabilizer.lens_profile_db.clone();
        core::run_threaded(move || {
            if let Ok(Ok(body)) = ureq::get("https://api.gyroflow.xyz/rate?get_ratings=1").call().map(|x| x.into_body().read_to_string()) {
                db.write().set_profile_ratings(body.as_str());
                update(());
            }
        });
    }

    fn list_gpu_devices(&self) {
        let finished = util::qt_queued_callback(QPointer::from(self as &Self), |this, list: Vec<String>| {
            this.gpu_list_loaded(util::serde_json_to_qt_array(&serde_json::json!(list)))
        });
        self.stabilizer.list_gpu_devices(finished);
    }
    fn set_rendering_gpu_type_from_name(&self, name: String) {
        rendering::set_gpu_type_from_name(&name);
    }

    fn export_preset(&self, url: QUrl, content: QJsonObject, save_type: QString, preset_name: QString) -> QString {
        let save_type = save_type.to_string();
        let mut url = util::qurl_to_encoded(url);
        if url.is_empty() {
            let path = fpvflow_core::settings::data_dir().join("lens_profiles");
            match save_type.as_ref() {
                "lens" => {
                    url = filesystem::path_to_url(path.join(&format!("{preset_name}.gyroflow")).to_str().unwrap_or_default())
                },
                "default" => {
                    url = filesystem::path_to_url(path.join("default.gyroflow").to_str().unwrap_or_default())
                }
                _ => { ::log::error!("Unknown save_type: {save_type}"); }
            }
        }
        let mut contents = content.to_json_pretty().to_slice().to_vec();
        // `zoom_limit_whole_clip` turned on because the project came from before it existed belongs to that project, a
        // new preset gets the current behavior
        if self.stabilizer.params.read().zoom_limit_whole_clip_from_old_file {
            if let Ok(mut obj) = serde_json::from_slice::<serde_json::Value>(&contents) {
                if let Some(v) = obj.get_mut("stabilization").and_then(|x| x.get_mut("zoom_limit_whole_clip")) {
                    *v = serde_json::Value::Bool(false);
                    if let Ok(new_contents) = serde_json::to_vec_pretty(&obj) { contents = new_contents; }
                }
            }
        }
        if let Err(e) = filesystem::write(&url, &contents) {
            self.error(QString::from("An error occurred: %1"), QString::from(e.to_string()), QString::default());
        }
        QString::from(filesystem::display_url(&url))
    }

    fn export_full_metadata(&self, url: QUrl, gyro_url: QUrl) {
        let result = || -> Result<(), core::GyroflowCoreError> {
            let contents = fpvflow_core::gyro_export::export_full_metadata(&util::qurl_to_encoded(gyro_url), &self.stabilizer)?;
            Ok(filesystem::write(&util::qurl_to_encoded(url), contents.as_bytes())?)
        };
        if let Err(e) = result() {
            self.error(QString::from("An error occurred: %1"), QString::from(e.to_string()), QString::default());
        }
    }
    fn export_parsed_metadata(&self, url: QUrl) {
        if let Ok(contents) = serde_json::to_string_pretty(&self.stabilizer.gyro.read().file_metadata) {
            if let Err(e) = filesystem::write(&util::qurl_to_encoded(url), contents.as_bytes()) {
                self.error(QString::from("An error occurred: %1"), QString::from(e.to_string()), QString::default());
            }
        }
    }
    fn export_gyro_data(&self, url: QUrl, fields: QJsonObject) {
        let url = util::qurl_to_encoded(url);
        let filename = filesystem::get_filename(&url).to_ascii_lowercase();

        let contents = fpvflow_core::gyro_export::export_gyro_data(&filename, fields.to_json().to_str().unwrap(), &self.stabilizer);
        if let Err(e) = filesystem::write(&url, contents.as_bytes()) {
            self.error(QString::from("An error occurred: %1"), QString::from(e.to_string()), QString::default());
        }
    }

    fn set_keyframe(&self, typ: String, timestamp_us: i64, value: f64) {
        if let Ok(kf) = KeyframeType::from_str(&typ) {
            self.stabilizer.set_keyframe(&kf, timestamp_us, value);
            self.keyframes_changed();
            self.request_recompute();
            self.chart_data_changed();
        }
    }
    fn set_keyframe_easing(&self, typ: String, timestamp_us: i64, easing: String) {
        if let Ok(kf) = KeyframeType::from_str(&typ) {
            if let Ok(e) = Easing::from_str(&easing) {
                self.stabilizer.set_keyframe_easing(&kf, timestamp_us, e);
                self.keyframes_changed();
                self.request_recompute();
                self.chart_data_changed();
            }
        }
    }
    fn keyframe_easing(&self, typ: String, timestamp_us: i64) -> String {
        if let Ok(kf) = KeyframeType::from_str(&typ) {
            if let Some(e) = self.stabilizer.keyframe_easing(&kf, timestamp_us) {
                return e.to_string();
            }
        }
        String::new()
    }
    fn set_keyframe_timestamp(&self, typ: String, id: u32, timestamp_us: i64) {
        if let Ok(kf) = KeyframeType::from_str(&typ) {
            self.stabilizer.set_keyframe_timestamp(&kf, id, timestamp_us);
            self.keyframes_changed();
            self.request_recompute();
            self.chart_data_changed();
        }
    }
    fn keyframe_id(&self, typ: String, timestamp_us: i64) -> u32 {
        if let Ok(kf) = KeyframeType::from_str(&typ) {
            if let Some(e) = self.stabilizer.keyframe_id(&kf, timestamp_us) {
                return e;
            }
        }
        0
    }
    fn remove_keyframe(&self, typ: String, timestamp_us: i64) {
        if let Ok(kf) = KeyframeType::from_str(&typ) {
            self.stabilizer.remove_keyframe(&kf, timestamp_us);
            self.keyframes_changed();
            self.request_recompute();
            self.chart_data_changed();
        }
    }
    fn clear_keyframes_type(&self, typ: String) {
        if let Ok(kf) = KeyframeType::from_str(&typ) {
            self.stabilizer.clear_keyframes_type(&kf);
            self.keyframes_changed();
            self.request_recompute();
            self.chart_data_changed();
        }
    }
    fn keyframe_value_at_video_timestamp(&self, typ: String, timestamp_ms: f64) -> QJSValue {
        if let Ok(typ) = KeyframeType::from_str(&typ) {
            if let Some(v) = self.stabilizer.keyframe_value_at_video_timestamp(&typ, timestamp_ms) {
                return QJSValue::from(v);
            }
        }
        QJSValue::default()
    }
    fn is_keyframed(&self, typ: String) -> bool {
        if let Ok(typ) = KeyframeType::from_str(&typ) {
            return self.stabilizer.is_keyframed(&typ);
        }
        false
    }

    fn update_keyframe_values(&self, mut timestamp_ms: f64) {
        let keyframes = self.stabilizer.keyframes.read();
        timestamp_ms /= keyframes.timestamp_scale.unwrap_or(1.0);
        for kf in keyframes.get_all_keys() {
            if let Some(v) = keyframes.value_at_video_timestamp(kf, timestamp_ms) {
                self.keyframe_value_updated(kf.to_string(), v);
            }
        }
    }

    fn has_gravity_vectors(&self) -> bool {
        self.stabilizer.gyro.read().file_metadata.read().gravity_vectors.as_ref().map(|v| !v.is_empty()).unwrap_or_default()
    }
    fn has_per_frame_focal_length(&self) -> bool {
        self.stabilizer.gyro.read().file_metadata.read().has_per_frame_focal_length()
    }
    /// The metadata's focal length changes, or the lens's own through its breathing: there's a focal length curve to
    /// chart and to smooth
    fn has_varying_focal_length(&self) -> bool {
        self.stabilizer.gyro.read().file_metadata.read().has_varying_focal_length()
    }
    fn has_lens_breathing(&self) -> bool {
        !self.stabilizer.gyro.read().file_metadata.read().lens_breathing.is_empty()
    }
    fn get_lens_breathing_enabled(&self) -> bool {
        self.stabilizer.params.read().lens_breathing_enabled
    }
    fn set_lens_breathing_enabled(&mut self, v: bool) {
        self.stabilizer.params.write().lens_breathing_enabled = v;
        self.request_recompute();
    }
    fn get_output_projection(&self) -> i32 {
        self.stabilizer.params.read().output_projection
    }

    fn get_focal_length_smoothing_enabled(&self) -> bool {
        self.stabilizer.params.read().focal_length_smoothing_enabled
    }
    fn set_focal_length_smoothing_enabled(&mut self, v: bool) {
        self.stabilizer.params.write().focal_length_smoothing_enabled = v;
        self.request_recompute();
    }

    fn get_focal_length_max_zoom_rate(&self) -> f64 {
        self.stabilizer.params.read().focal_length_max_zoom_rate
    }
    fn set_focal_length_max_zoom_rate(&mut self, v: f64) {
        self.stabilizer.params.write().focal_length_max_zoom_rate = v.clamp(0.01, 10.0);
        self.request_recompute();
    }

    fn get_lens_metadata_delay_frames(&self) -> i32 {
        self.stabilizer.params.read().lens_metadata_delay_frames
    }
    fn set_lens_metadata_delay_frames(&mut self, v: i32) {
        let v = v.clamp(-30, 30);
        if self.stabilizer.params.read().lens_metadata_delay_frames == v { return; }
        self.stabilizer.params.write().lens_metadata_delay_frames = v;
        self.lens_metadata_delay_changed();
        self.request_recompute();
    }

    fn check_external_sdk(&self, filename: QString) -> bool {
        let filename = filename.to_string();
        crate::external_sdk::requires_install(&filename)
    }
    fn install_external_sdk(&self, url: QString) {
        let url = url.to_string();
        let filename = if url == "ffmpeg_gpl" { url.clone() } else { filesystem::get_filename(&url) };
        let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, (percent, sdk_name, error_string): (f64, &'static str, String)| {
            this.external_sdk_progress(percent, QString::from(sdk_name), QString::from(error_string), QString::from(url.clone()));
        });
        let sdkbase = fpvflow_core::settings::get_str("sdkBase", "");
        crate::external_sdk::install(&filename, &sdkbase, progress);
    }

    /// Write `<name>_gyrofix.<ext>` next to the motion data file with the DJI Gyrogate bursts
    /// removed. Reports through `gyrogate_copy_progress`; `report` is the JSON of
    /// `gyrogate::file::FileRepairReport`, and `url` the copy, empty when none was written.
    fn save_gyrogate_copy(&self, strength: f64) {
        let src_url = self.stabilizer.gyro.read().file_url.clone();
        let src = std::path::PathBuf::from(filesystem::url_to_path(&src_url));
        if src_url.is_empty() || !src.is_file() {
            self.gyrogate_copy_progress(1.0, QString::from("The motion data file was not found."), QString::default(), QString::default());
            return;
        }
        let dst = fpvflow_core::gyrogate::file::corrected_copy_path(&src);
        let dst_url = filesystem::path_to_url(&dst.to_string_lossy());
        let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, (percent, error_string, url, report): (f64, String, String, String)| {
            this.gyrogate_copy_progress(percent, QString::from(error_string), QString::from(url), QString::from(report));
        });
        core::run_threaded(move || {
            let settings = fpvflow_core::gyrogate::Settings::from_strength(strength);
            let step = progress.clone();
            // repair_file reports every metadata sample; forward whole percents only.
            let last_percent = AtomicUsize::new(0);
            let report_progress = move |p: f64| {
                let percent = (p.min(0.99) * 100.0) as usize;
                if last_percent.swap(percent, SeqCst) != percent {
                    step((percent as f64 / 100.0, String::new(), String::new(), String::new()));
                }
            };
            let result = fpvflow_core::gyrogate::file::repair_file(&src, &dst, &settings, report_progress, Arc::new(AtomicBool::new(false)));
            match result {
                Ok(report) => {
                    let url = if report.written { dst_url } else { String::new() };
                    progress((1.0, String::new(), url, serde_json::to_string(&report).unwrap_or_default()));
                }
                Err(e) => {
                    ::log::error!("Gyrogate copy of {}: {e}", src.display());
                    progress((1.0, e.to_string(), String::new(), String::new()));
                }
            }
        });
    }

    fn mp4_merge(&self, file_list: QStringList, output_folder: QUrl, output_filename: QString) {
        let output_folder = util::qurl_to_encoded(output_folder);
        let output_filename = output_filename.to_string();
        // On Android a file that doesn't exist yet has no URL: it's created once every check passed
        let output_url = filesystem::get_file_url(&output_folder, &output_filename, false);

        let mut file_list: Vec<String> = file_list.into_iter().map(QString::to_string).collect();
        file_list.sort_by(|a, b| human_sort::compare(a, b));

        ::log::debug!("Merging files: {:?}", &file_list);
        if file_list.len() < 2 {
            self.mp4_merge_progress(1.0, QString::from("Not enough files!"), QString::default());
            return;
        }
        if output_folder.is_empty() || output_filename.is_empty() {
            self.mp4_merge_progress(1.0, QString::from("Empty output path!"), QString::default());
            return;
        }
        let first_url = file_list.first().unwrap().clone();
        // The video loaded here, which its player has open
        let loaded_url = self.stabilizer.input_file.read().url.clone();
        let out = output_url.clone();
        let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, (percent, error_string, url): (f64, String, Option<String>)| {
            this.mp4_merge_progress(percent, QString::from(error_string), QString::from(url.as_deref().unwrap_or(out.as_str())));
        });
        core::run_threaded(move || {
            let mut vidinfo = None;
            for x in &file_list {
                match rendering::ffmpeg_processor::FfmpegProcessor::get_video_info(x, None) {
                    Ok(x) => {
                        if vidinfo.is_none() {
                            vidinfo = Some(x);
                            continue;
                        }
                        if let Some(vidinfo) = &vidinfo {
                            // Parts of one recording: the rate it records at (`base_fps`), as mp4-merge keeps every frame's own
                            // duration, so a part's dropped frames don't make it another recording
                            if vidinfo.width != x.width || vidinfo.height != x.height || (vidinfo.base_fps * 100.0).round() as i32 != (x.base_fps * 100.0).round() as i32 || vidinfo.rotation != x.rotation {
                                progress((1.0, format!("Video metadata mismatch: {}x{}@{:.2} {}° vs {}x{}@{:.2} {}°", vidinfo.width, vidinfo.height, vidinfo.base_fps, vidinfo.rotation, x.width, x.height, x.base_fps, x.rotation), None));
                                return;
                            }
                        }
                    },
                    Err(e) => { progress((1.0, format!("Failed to read file metadata: {x}: {e:?}"), None)); return; }
                }
            }

            let mut opened = Vec::with_capacity(file_list.len());
            for x in &file_list {
                match filesystem::open_file(&x, false, false) {
                    Ok(x) => { opened.push(x); },
                    Err(e) => { progress((1.0, format!("Failed to open file: {x}: {e:?}"), None)); return; }
                }
            }
            if let Err(e) = Self::check_merge_outputs(&opened, &file_list, &output_folder, &output_filename) {
                progress((1.0, e, None));
                return;
            }
            let target = match MergeOutput::check(&output_folder, &output_filename, &loaded_url) {
                Ok(x) => x,
                Err(e) => { progress((1.0, e, None)); return; }
            };
            let mut file_references: Vec<(&mut std::fs::File, usize)> = opened.iter_mut().map(|x| { let s = x.size as usize; (x.get_file(), s) }).collect();
            let mut output = match MergeOutput::create(target) {
                Ok(x) => x,
                Err(e) => { progress((1.0, e, None)); return; }
            };
            let output_url = output.url.clone();
            let res = mp4_merge::join_file_streams(&mut file_references, output.file(), |p| progress((p.min(0.9999), String::default(), Some(output_url.clone()))))
                .map_err(|e| e.to_string())
                .and_then(|_| output.commit());
            match res {
                Ok(_) => {
                    if let Err(e) = Self::merge_gcsv(&file_list, &output_folder, &output_filename) {
                        ::log::error!("Failed to merge .gcsv files: {:?}", e);
                    }

                    crate::util::update_file_times(&output_url, &first_url, None);

                    progress((1.0, String::default(), Some(output_url)))
                },
                Err(e) => progress((1.0, e, Some(output_url)))
            }
        });
    }
    /// Refuses to merge into a file that the merge reads: the output, or the motion data merged next to it (`.gcsv`), when it's
    /// one of the files merged or their motion data. By file identity, so another spelling of its path, a letter case variant or
    /// a link of it is refused too. Before anything is created or written
    fn check_merge_outputs(inputs: &[filesystem::FileWrapper], file_list: &[String], output_folder: &str, output_filename: &str) -> Result<(), String> {
        let error = |e: filesystem::FilesystemError| format!("Failed to check the output: {e:?}");
        let mut read = Vec::with_capacity(inputs.len() * 2);
        for (x, url) in inputs.iter().zip(file_list) {
            read.push((x.id().map_err(error)?, url.clone()));
        }
        // The .gcsv files `merge_gcsv` reads, and the one it writes when there are any
        let mut written = vec![filesystem::get_file_url(output_folder, output_filename, false)];
        let mut gcsv = false;
        for x in file_list {
            let folder = filesystem::get_folder(x);
            let gcsv_name = filesystem::filename_with_extension(&filesystem::get_filename(x), "gcsv");
            if filesystem::exists_in_folder(&folder, &gcsv_name) {
                let url = filesystem::get_file_url(&folder, &gcsv_name, false);
                if let Some(id) = filesystem::file_id(&url).map_err(error)? {
                    read.push((id, url));
                    gcsv = true;
                }
            }
        }
        if gcsv {
            written.push(filesystem::get_file_url(output_folder, &filesystem::filename_with_extension(output_filename, "gcsv"), false));
        }
        for out in &written {
            let Some(id) = filesystem::file_id(out).map_err(error)? else { continue; };
            if let Some((_, url)) = read.iter().find(|x| x.0 == id) {
                return Err(format!("Merging into {} would destroy {}, which is being merged. Choose another name or folder for the output.", filesystem::display_url(out), filesystem::display_url(url)));
            }
        }
        Ok(())
    }
    fn merge_gcsv(file_list: &[String], output_folder: &str, output_filename: &str) -> Result<(), fpvflow_core::GyroflowCoreError> {
        use std::io::{ BufRead, Write, Seek, SeekFrom };
        let mut last_diff = 0.0;
        let mut last_timestamp = 0.0;
        let mut add_timestamp = 0.0;
        let mut output_gcsv = None;
        let mut first_file = true;
        let mut sync_points = Vec::new();
        let mut time_scale = 0.001; // default to millisecond
        let mut headers_end_position = None;

        let do_add_timestamp = || -> Option<bool> {
            let mut last_timestamp = None;
            for x in file_list {
                let gcsv_name = filesystem::filename_with_extension(&filesystem::get_filename(x), "gcsv");
                let gcsv_url = filesystem::get_file_url(&filesystem::get_folder(x), &gcsv_name, false);
                let mut file = filesystem::open_file(&gcsv_url, false, false).ok()?;
                let mut is_data = false;
                for line in std::io::BufReader::new(file.get_file()).lines() {
                    let line = line.ok()?;
                    if !is_data {
                        if line.starts_with("t,") || line.starts_with("time,") {
                            is_data = true;
                            continue;
                        }
                    } else if line.contains(',') {
                        if let Ok(timestamp) = line.split(',').next().unwrap().parse::<f64>() {
                            if let Some(last_timestamp) = last_timestamp {
                                // If timestamp is not continuous
                                if timestamp < last_timestamp {
                                    return Some(true);
                                }
                            }
                            last_timestamp = Some(timestamp);
                        }
                    }
                }
            }
            Some(false)
        }().unwrap_or(true);

        for x in file_list {
            let filename = filesystem::get_filename(x);
            let folder = filesystem::get_folder(x);
            let gcsv_name = filesystem::filename_with_extension(&filename, "gcsv");
            let gcsv_url = filesystem::get_file_url(&folder, &gcsv_name, false);
            if filesystem::exists_in_folder(&folder, &gcsv_name) {
                let mut is_data = false;
                if let Ok(mut file) = filesystem::open_file(&gcsv_url, false, false) {
                    if output_gcsv.is_none() {
                        let out_url = filesystem::get_file_url(&output_folder, &filesystem::filename_with_extension(output_filename, "gcsv"), true);
                        output_gcsv = Some(filesystem::open_file(&out_url, true, true)?);
                    }
                    for (i, line) in std::io::BufReader::new(file.get_file()).lines().enumerate() {
                        let mut line = line?;
                        if i == 0 && !line.contains("GYROFLOW IMU LOG") && !line.contains("CAMERA IMU LOG") {
                            return Ok(()); // not a .gcsv file
                        }
                        if !is_data {
                            if line.starts_with("tscale,") {
                                if let Ok(ts) = line.strip_prefix("tscale,").unwrap().parse::<f64>() {
                                    time_scale = ts;
                                }
                            }
                            if line.starts_with("t,") || line.starts_with("time,") {
                                is_data = true;
                                if !first_file {
                                    sync_points.push((add_timestamp * time_scale - 0.5) * 1000.0);
                                    sync_points.push((add_timestamp * time_scale + 0.5) * 1000.0);
                                    sync_points.push((add_timestamp * time_scale + 1.0) * 1000.0);
                                    sync_points.push((add_timestamp * time_scale + 2.0) * 1000.0);
                                    sync_points.push((add_timestamp * time_scale + 2.5) * 1000.0);
                                    continue;
                                } else {
                                    headers_end_position = Some(output_gcsv.as_mut().unwrap().get_file().stream_position()?);
                                    writeln!(output_gcsv.as_mut().unwrap().get_file(), "additional_sync_points,{}", " ".repeat(1024))?; // 1kb of placeholder spaces
                                }
                            }
                        } else if line.contains(',') {
                            if let Ok(timestamp) = line.split(',').next().unwrap().parse::<f64>() {
                                last_diff = timestamp - last_timestamp;
                                last_timestamp = timestamp;
                                let new_timestamp = timestamp + add_timestamp;
                                line = [new_timestamp.to_string()].into_iter().chain(line.split(',').skip(1).map(str::to_string)).join(",");
                            }
                        }
                        if first_file || is_data {
                            writeln!(output_gcsv.as_mut().unwrap().get_file(), "{}", line)?;
                        }
                    }
                }
                if do_add_timestamp {
                    add_timestamp += last_timestamp + last_diff;
                }
                last_timestamp = 0.0;
            }
            first_file = false;
        }
        if !sync_points.is_empty() && output_gcsv.is_some() && headers_end_position.is_some() {
            let output_gcsv = &mut output_gcsv.as_mut().unwrap().get_file();
            output_gcsv.seek(SeekFrom::Start(headers_end_position.unwrap()))?;
            write!(output_gcsv, "additional_sync_points,{}", sync_points.into_iter().map(|x| format!("{:.3}", x)).join(";"))?;
        }
        Ok(())
    }

    // ---------- REDline conversion ----------
    fn find_redline(&self) -> QString {
        QString::from(crate::external_sdk::r3d::REDSdk::find_redline())
    }
    // ---------- REDline conversion ----------

    fn play_sound(&self, typ: String) {
        core::run_threaded(move || {
            use std::io::{ Cursor, Error, ErrorKind };
            let _ = (|| -> Result<(), Box<dyn std::error::Error>> {
                let source = match typ.as_ref() {
                    "success" => include_bytes!("../resources/success.ogg") as &[u8],
                    "error"   => include_bytes!("../resources/error.ogg") as &[u8],
                    _ => { return Err(Error::new(ErrorKind::Other, "").into()) }
                };
                {
                    let stream_handle = rodio::DeviceSinkBuilder::open_default_sink()?;
                    let sink = rodio::Player::connect_new(stream_handle.mixer());
                    sink.append(rodio::Decoder::new(Cursor::new(source))?);
                    sink.sleep_until_end();
                }
                Ok(())
            })();
        });
    }

    fn has_per_frame_lens_data(&self) -> bool {
        let gyro = self.stabilizer.gyro.read();
        let md = gyro.file_metadata.read();
        md.camera_stab_data.len() > 1 || md.lens_geometry_count() > 1 || md.lens_positions.len() > 1 || md.has_mesh_correction()
    }
    fn has_ai_optical_flow(&self) -> bool { cfg!(feature = "ai-optical-flow") }
    fn export_stmap(&self, folder_url: QUrl, per_frame: bool) {
        let folder_url = util::qurl_to_encoded(folder_url);
        let frame_count = self.stabilizer.params.read().frame_count;

        let progress = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, (ready, total): (usize, usize)| {
            this.stmap_progress(ready as f64 / total as f64, ready, total);
        });
        let err = util::qt_queued_callback_mut(QPointer::from(self as &Self), |this, msg: String| {
            this.error(QString::from("An error occurred: %1"), QString::from(msg), QString::default());
        });

        self.cancel_flag.store(false, SeqCst);
        let cancel_flag = self.cancel_flag.clone();

        let total = if per_frame { frame_count } else { 1 };
        let mut processed = 0;

        let stab = self.stabilizer.clone();
        {
            let params = stab.params.read();
            if params.size.0 <= 0 || params.size.1 <= 0 {
                self.error(QString::from("An error occurred: %1"), QString::from("Video is not loaded"), QString::default());
                return;
            }
        }

        core::run_threaded(move || {
            progress((0, total));
            for (fname_base, frame, dist, undist) in fpvflow_core::stmap::generate_stmaps(&stab, per_frame) {
                if let Err(e) = filesystem::write(&filesystem::get_file_url(&folder_url, &format!("{fname_base}-undistort-{frame}.exr"), true), &undist) {
                    return err(e.to_string());
                }
                if let Err(e) = filesystem::write(&filesystem::get_file_url(&folder_url, &format!("{fname_base}-redistort-{frame}.exr"), true), &dist) {
                    return err(e.to_string());
                }

                processed += 1;
                progress((processed, total));

                if cancel_flag.load(SeqCst) { break; }
            }
            progress((total, total));
        });
    }

    fn is_nle_installed(&self) -> bool {
        #[cfg(any(target_os = "windows", target_os = "macos"))] {
            crate::nle_plugins::is_nle_installed("openfx") || crate::nle_plugins::is_nle_installed("adobe")
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))] { false }
    }
    fn nle_plugins(&self, command: QString, typ: QString) -> QString {
        #[cfg(any(target_os = "windows", target_os = "macos"))] {
            let typ = typ.to_string();
            let command = command.to_string();
            let result = match command.as_ref() {
                "install" | "latest_version" => {
                    let command2 = QString::from(command.clone());
                    let signal = util::qt_queued_callback_mut(QPointer::from(self as &Self), move |this, r: String| {
                        this.nle_plugins_result(command2.clone(), QString::from(r));
                    });
                    core::run_threaded(move || {
                        let plugins_base = fpvflow_core::settings::get_str("pluginsBase", "");
                        let result = match command.as_ref() {
                            "install" => crate::nle_plugins::install(&typ, plugins_base),
                            "latest_version" => crate::nle_plugins::latest_version().ok_or(std::io::Error::new(std::io::ErrorKind::Other, "Failed to check version")),
                            _ => Err(std::io::Error::new(std::io::ErrorKind::Other, format!("Unknown command {command}")))
                        };
                        match result {
                            Ok(r) => signal(r),
                            Err(e) => signal(format!("An error occurred: {e:?}"))
                        }
                    });
                    Ok(String::new())
                }
                "detect" => crate::nle_plugins::detect(&typ),
                "is_nle_installed" => Ok(format!("{}", crate::nle_plugins::is_nle_installed(&typ))),
                _ => Err(std::io::Error::new(std::io::ErrorKind::Other, format!("Unknown command {command}")))
            };
            match result {
                Ok(r) => QString::from(r),
                Err(e) => QString::from(format!("An error occurred: {e:?}"))
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))] { QString::default() }
    }

    // Utilities
    fn get_username(&self) -> QString { let realname = whoami::realname().unwrap_or_default(); QString::from(if realname.is_empty() { whoami::username().unwrap_or_default() } else { realname }) }
    fn image_to_b64(&self, img: QImage) -> QString { util::image_to_b64(img) }
    fn copy_to_clipboard(&self, text: QString) { util::copy_to_clipboard(text) }
    fn data_folder(&self) -> QUrl { QUrl::from(QString::from(fpvflow_core::filesystem::path_to_url(fpvflow_core::settings::data_dir().to_str().unwrap_or_default()))) }

    /// The frame rate an image of a sequence records (a CinemaDNG frame's FrameRate tag), 0 when it doesn't record one
    fn image_sequence_frame_rate(&self, url: QUrl) -> f64 {
        rendering::image_sequence_frame_rate(&util::qurl_to_encoded(url))
    }

    /// The input file that rendering the video loaded to `filename` in `folder` with `codec` would write over, as it's shown
    /// (`rendering::output_overwrites_input`, which the render refuses), empty when it wouldn't
    fn output_overwrites_input(&self, folder: QUrl, filename: QString, codec: QString) -> QString {
        let frame_count = self.stabilizer.params.read().frame_count;
        let output_frames = rendering::is_sequence_codec(&codec.to_string()).then_some(frame_count);
        let input_file = self.stabilizer.input_file.read().clone();
        QString::from(rendering::output_overwrites_input(&input_file, frame_count, &util::qurl_to_encoded(folder), &filename.to_string(), output_frames, &AtomicBool::new(false)).unwrap_or_default())
    }
}

/// Where the merged file goes, as [`MergeOutput::check`] found it
struct MergeTarget {
    folder: String,
    filename: String,
    /// The file that gets the merged file: the output, or the file at the end of the symbolic links there
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    path: std::path::PathBuf,
}

/// The merged file while it's written.
///
/// On desktop it's a [`filesystem::TempOutput`]: a new file next to the file that gets the output's name, which it gets only
/// once it's complete and on disk, so a merge that fails never leaves a partial file under that name, nor truncates the file
/// that was there (which the user agreed to replace). On Android and iOS, where the render writes in place too, it's the output
/// itself: removed when the merge fails, unless it was there before
struct MergeOutput {
    url: String,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    temp: filesystem::TempOutput,
    #[cfg(any(target_os = "android", target_os = "ios"))]
    file: Option<filesystem::FileWrapper>,
    #[cfg(any(target_os = "android", target_os = "ios"))]
    created: bool,
}
impl MergeOutput {
    /// Checks, before anything is created, that the merged file can get the output's name once it's complete, where creating
    /// the output could before ([`filesystem::output_target`], as the render does). On desktop:
    /// - a symbolic link there is followed, as creating the file followed it: the file at the end of its links is the one
    ///   replaced, or the one created where they point, and the links stay;
    /// - an existing file is replaced only where it can be written to;
    /// - on Windows, also only where the rename at the end can replace it: a program that has it open without letting it be
    ///   deleted keeps it from that. FFmpeg opens files so, and with it the player the video loaded here (`loaded_url`)
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn check(folder: &str, filename: &str, loaded_url: &str) -> Result<MergeTarget, String> {
        let url = filesystem::get_file_url(folder, filename, false);
        match filesystem::output_target(&url, filesystem::Overwrite::Rename) {
            Ok(path) => Ok(MergeTarget { folder: folder.to_owned(), filename: filename.to_owned(), path }),
            Err(filesystem::OutputError::Busy(_)) => Err(Self::busy(&url, loaded_url)),
            Err(e) => Err(e.to_string())
        }
    }
    /// Android and iOS: the output is written in place, opened as it was before
    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn check(folder: &str, filename: &str, _loaded_url: &str) -> Result<MergeTarget, String> {
        Ok(MergeTarget { folder: folder.to_owned(), filename: filename.to_owned() })
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn create(target: MergeTarget) -> Result<Self, String> {
        let url = filesystem::get_file_url(&target.folder, &target.filename, false);
        // A name of the merge's own, hidden on Unix: the render writes to `<output>.tmp`
        let name = |file: &std::ffi::OsStr, n: u32| {
            let mut name = std::ffi::OsString::from(".");
            name.push(file);
            name.push(if n == 0 { ".mp4merge-partial".to_owned() } else { format!(".{n}.mp4merge-partial") });
            name
        };
        let temp = filesystem::TempOutput::create(&url, target.path, name).map_err(|e| e.to_string())?;
        Ok(Self { url, temp })
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn create(target: MergeTarget) -> Result<Self, String> {
        let (folder, filename) = (&target.folder, &target.filename);
        let mut url = filesystem::get_file_url(folder, filename, false);
        let created = !filesystem::exists(&url);
        if url.is_empty() {
            url = filesystem::get_file_url(folder, filename, true);
        }
        match filesystem::open_file(&url, true, true) {
            Ok(file) => Ok(Self { url, file: Some(file), created }),
            Err(e) => {
                if created && !url.is_empty() { let _ = filesystem::remove_file(&url); }
                Err(format!("Failed to create file: {url}: {e:?}"))
            }
        }
    }
    fn file(&mut self) -> &mut std::fs::File {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        { self.temp.file() }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        { self.file.as_mut().unwrap().get_file() }
    }
    /// The merge is complete: on desktop, the output gets its name. Where only that rename fails (a program opened the file
    /// there while the merge ran), the merged file is kept, and the error says where, as the render keeps its file
    fn commit(self) -> Result<(), String> {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.temp.publish().map_err(|e| e.to_string())
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let mut this = self;
            this.created = false;
            Ok(())
        }
    }
}
#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl MergeOutput {
    /// The error for an output (`url`) that a program has open, which keeps it from being replaced: it says so where that's the
    /// player here, with the video loaded (`loaded_url`)
    fn busy(url: &str, loaded_url: &str) -> String {
        let output = filesystem::display_url(url);
        if !loaded_url.is_empty() && filesystem::is_same_file(url, loaded_url).unwrap_or(false) {
            format!("The output {output} is the video loaded in Gyroflow, which keeps it from being replaced. Load another video first, or choose another name or folder for the output.")
        } else {
            filesystem::OutputError::Busy(output).to_string()
        }
    }
}
/// On desktop the [`filesystem::TempOutput`] removes itself
#[cfg(any(target_os = "android", target_os = "ios"))]
impl Drop for MergeOutput {
    fn drop(&mut self) {
        drop(self.file.take());
        if self.created {
            filesystem::remove_file(&self.url).unwrap_or_else(|e| ::log::error!("Failed to remove the partial merge output {}: {e:?}", self.url));
        }
    }
}

#[derive(Default, QObject)]
pub struct Filesystem {
    base: qt_base_class!(trait QObject),

    exists_in_folder:         qt_method!(fn(&self, folder: QUrl, filename: QString) -> bool),
    can_create_file:          qt_method!(fn(&self, folder: QUrl, filename: QString) -> bool),
    exists:                   qt_method!(fn(&self, url: QUrl) -> bool),
    get_filename:             qt_method!(fn(&self, url: QUrl) -> QString),
    get_folder:               qt_method!(fn(&self, url: QUrl) -> QString),
    filename_with_extension:  qt_method!(fn(&self, filename: QString, ext: QString) -> QString),
    filename_with_suffix:     qt_method!(fn(&self, filename: QString, suffix: QString) -> QString),
    open_file_externally:     qt_method!(fn(&self, url: QUrl)),
    path_to_url:              qt_method!(fn(&self, path: QString) -> QUrl),
    get_file_url:             qt_method!(fn(&self, folder: QUrl, filename: String, can_create: bool) -> QUrl),
    url_to_path:              qt_method!(fn(&self, url: QUrl) -> QString),
    display_url:              qt_method!(fn(&self, url: QUrl) -> QString),
    display_folder_filename:  qt_method!(fn(&self, folder: QUrl, filename: QString) -> QString),
    catch_url_open:           qt_method!(fn(&self, url: QUrl)),
    remove_file:              qt_method!(fn(&self, url: QUrl)),
    folder_access_granted:    qt_method!(fn(&self, url: QUrl)),
    move_to_trash:            qt_method!(fn(&self, url: QUrl)),
    save_allowed_folders:     qt_method!(fn(&self)),
    restore_allowed_folders:  qt_method!(fn(&self)),
    get_next_file_url:        qt_method!(fn(&self, current_url: QUrl, index: i32) -> QUrl),
    is_same_file:             qt_method!(fn(&self, url: QUrl, other: QUrl) -> bool),
    url_opened:               qt_signal!(url: QUrl),
}
impl Filesystem {
    fn exists_in_folder(&self, folder: QUrl, filename: QString) -> bool { filesystem::exists_in_folder(&util::qurl_to_encoded(folder), &filename.to_string()) }
    fn can_create_file(&self, folder: QUrl, filename: QString) -> bool { filesystem::can_create_file(&util::qurl_to_encoded(folder), &filename.to_string()) }
    fn exists(&self, url: QUrl) -> bool { filesystem::exists(&util::qurl_to_encoded(url)) }
    fn get_filename(&self, url: QUrl) -> QString { QString::from(filesystem::get_filename(&util::qurl_to_encoded(url))) }
    fn get_folder(&self, url: QUrl) -> QString { QString::from(filesystem::get_folder(&util::qurl_to_encoded(url))) }
    fn filename_with_extension(&self, filename: QString, ext: QString) -> QString { QString::from(filesystem::filename_with_extension(&filename.to_string(), &ext.to_string())) }
    fn filename_with_suffix(&self, filename: QString, suffix: QString) -> QString { QString::from(filesystem::filename_with_suffix(&filename.to_string(), &suffix.to_string())) }
    fn open_file_externally(&self, url: QUrl) { util::open_file_externally(url); }
    fn path_to_url(&self, path: QString) -> QUrl { QUrl::from(QString::from(filesystem::path_to_url(&path.to_string()))) }
    fn get_file_url(&self, folder: QUrl, filename: String, can_create: bool) -> QUrl { QUrl::from(QString::from(filesystem::get_file_url(&util::qurl_to_encoded(folder), &filename, can_create))) }
    fn url_to_path(&self, url: QUrl) -> QString { QString::from(filesystem::url_to_path(&util::qurl_to_encoded(url))) }
    fn display_url(&self, url: QUrl) -> QString { QString::from(filesystem::display_url(&util::qurl_to_encoded(url))) }
    fn display_folder_filename(&self, folder: QUrl, filename: QString) -> QString { QString::from(filesystem::display_folder_filename(&util::qurl_to_encoded(folder), &filename.to_string())) }
    fn catch_url_open(&self, url: QUrl) { util::dispatch_url_event(url.clone()); self.url_opened(url); }
    fn remove_file(&self, url: QUrl) { let _ = filesystem::remove_file(&util::qurl_to_encoded(url)); }
    /// Whether both URLs reach the same file (`filesystem::is_same_file`), `false` when that can't be told
    fn is_same_file(&self, url: QUrl, other: QUrl) -> bool { filesystem::is_same_file(&util::qurl_to_encoded(url), &util::qurl_to_encoded(other)).unwrap_or_default() }
    fn folder_access_granted(&self, url: QUrl) { filesystem::folder_access_granted(&util::qurl_to_encoded(url)); }
    fn save_allowed_folders(&self) {
        let list = filesystem::get_allowed_folders();
        if !list.is_empty() {
            fpvflow_core::settings::set("allowedUrls", list.into());
        }
    }
    fn restore_allowed_folders(&self) {
        if let Ok(saved) = serde_json::from_value::<Vec<String>>(fpvflow_core::settings::get("allowedUrls", Default::default())) {
            if !saved.is_empty() {
                filesystem::restore_allowed_folders(&saved);
            }
        }
    }

    fn move_to_trash(&self, url: QUrl) {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let url = QString::from(url).to_string();
            if let Err(e) = filesystem::remove_file(&url) {
                ::log::error!("Failed to remove file: {e:?}");
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let path = filesystem::url_to_path(&util::qurl_to_encoded(url));
            ::log::info!("Moving file to trash: {path}");
            match trash::delete(path) {
                Ok(_) => { },
                Err(e) => ::log::error!("Failed to move file to trash: {e:?}"),
            }
        }
    }

    fn get_next_file_url(&self, current_url: QUrl, index: i32) -> QUrl {
        let current_url = util::qurl_to_encoded(current_url);

        let folder = filesystem::get_folder(&current_url);
        let filename = filesystem::get_filename(&current_url);

        let extensions = [ "mp4", "mov", "mxf", "mkv", "webm", "insv", "braw", "r3d", "nev", "crm" ];

        let list: Vec<(String, String)> = filesystem::list_folder(&folder)
            .into_iter()
            .filter(|x| { let x = x.0.to_ascii_lowercase(); extensions.iter().any(|ext| x.ends_with(ext)) })
            .sorted_by(|a, b| human_sort::compare(&a.0, &b.0))
            .collect();

        if let Some(current_index) = list.iter().position(|x| x.0 == filename) {
            if let Some(next_entry) = list.get((current_index as i32 + index) as usize) {
                return QUrl::from(QString::from(next_entry.1.clone()));
            }
        }
        QUrl::default()
    }
}
