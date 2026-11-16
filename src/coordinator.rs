use anyhow::{Context, Result};
use base64::prelude::*;
use log::{debug, info};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch, Mutex as TokioMutex};
use tokio::time::{sleep, Duration};

use crate::cancellation::GhostwriterCancellation;
use crate::config::Config;
use crate::device::FullSpeed;
use crate::embedded_assets::{for_colour_display, load_config};
use crate::keyboard::Keyboard;
use crate::llm_engine::{LLMEngine, ModelExecutionStatus};
use crate::placement::{changed_bands, enters_needed, lowest_content_row, row_to_tap, Band, Ink};
use crate::screenshot::Screenshot;
use crate::segmenter::ImageAnalyzer;
use crate::simulation::SimulationConfig;
use crate::touch::Touch;

/// Events that can trigger AI processing
#[derive(Debug, Clone)]
pub enum TriggerEvent {
    /// User touched the trigger corner
    UserTouch,
}

/// Progress states during AI processing
/// Uses ModelExecutionStatus for LLM operations, plus additional states for the full workflow
#[derive(Debug, Clone, PartialEq)]
pub enum ProgressState {
    /// No processing happening
    Idle,
    /// Waiting for user trigger
    WaitingForTrigger,
    /// Taking screenshot
    TakingScreenshot,
    /// LLM execution state
    LlmState(ModelExecutionStatus),
    /// Processing completed successfully
    Done,
}

/// Communication channels for the coordinator
pub struct CoordinatorChannels {
    /// Send trigger events to coordinator
    pub trigger_tx: mpsc::Sender<TriggerEvent>,
    /// Receive trigger events in coordinator
    pub trigger_rx: mpsc::Receiver<TriggerEvent>,

    /// Broadcast progress state updates
    pub progress_tx: watch::Sender<ProgressState>,
    /// Receive progress state updates
    pub progress_rx: watch::Receiver<ProgressState>,
}

impl CoordinatorChannels {
    pub fn new() -> Self {
        let (trigger_tx, trigger_rx) = mpsc::channel(10);
        let (progress_tx, progress_rx) = watch::channel(ProgressState::Idle);

        Self {
            trigger_tx,
            trigger_rx,
            progress_tx,
            progress_rx,
        }
    }
}

impl Default for CoordinatorChannels {
    fn default() -> Self {
        Self::new()
    }
}

/// Task that waits for triggers and notifies the coordinator
pub async fn trigger_task(
    touch: Arc<tokio::sync::RwLock<Touch>>,
    trigger_tx: mpsc::Sender<TriggerEvent>,
    cancellation: Arc<GhostwriterCancellation>,
    no_trigger: bool,
) -> Result<()> {
    info!("Trigger task starting");

    loop {
        debug!("Trigger loop looping");

        if no_trigger {
            debug!("No-trigger mode: auto-triggering");
            if trigger_tx.send(TriggerEvent::UserTouch).await.is_err() {
                info!("Trigger receiver dropped, exiting trigger task");
                break;
            }
            // In no-trigger mode, wait a bit before next auto-trigger or check for cancellation
            tokio::select! {
                _ = sleep(Duration::from_millis(100)) => {
                    if cancellation.should_cancel_main() {
                        info!("Trigger task: cancelled in no-trigger mode");
                        break;
                    }
                }
                _ = async {
                    while !cancellation.should_cancel_main() {
                        sleep(Duration::from_millis(10)).await;
                    }
                } => {
                    info!("Trigger task: cancelled in no-trigger mode");
                    break;
                }
            }
            continue;
        }

        info!("Trigger task: waiting for touch trigger...");

        debug!("Trigger task: about to acquire touch write lock");
        let mut touch_guard = touch.write().await;
        debug!("Trigger task: acquired touch write lock, calling wait_for_trigger");

        match touch_guard.wait_for_trigger(&cancellation).await {
            Ok(()) => {
                debug!("Trigger task: wait_for_trigger returned Ok, touch detected");
                info!("Trigger task: touch detected");

                // Drop the lock before sending the event so processing_task can acquire it
                drop(touch_guard);
                debug!("Trigger task: dropped touch write lock");

                if trigger_tx.send(TriggerEvent::UserTouch).await.is_err() {
                    info!("Trigger receiver dropped, exiting trigger task");
                    break;
                }
                debug!("Trigger task: sent trigger event, continuing loop");

                // Give processing_task a moment to acquire the lock before we loop back
                sleep(Duration::from_millis(50)).await;
            }
            Err(e) => {
                debug!("Trigger task: wait_for_trigger returned Err: {}", e);
                if e.to_string().contains("cancelled") {
                    info!("Trigger task: cancelled (likely config change)");
                    return Ok(()); // Clean exit for restart
                } else {
                    info!("Trigger task: error waiting for trigger: {}", e);
                    return Err(e);
                }
            }
        }
    }

    debug!("Escaped from trigger task loop");

    Ok(())
}

/// Task that monitors for cancel touch during processing
pub async fn cancel_monitor_task(touch: Arc<tokio::sync::RwLock<Touch>>, cancellation: Arc<GhostwriterCancellation>) -> Result<()> {
    info!("Cancel monitor task: starting");

    // Wait for any touch to cancel
    match touch.write().await.wait_for_trigger(&cancellation).await {
        Ok(()) => {
            info!("Cancel monitor task: touch detected, cancelling processing");
            cancellation.cancel_execution();
            Ok(())
        }
        Err(e) => {
            if e.to_string().contains("cancelled") {
                info!("Cancel monitor task: processing completed before touch");
                Ok(())
            } else {
                info!("Cancel monitor task: error: {}", e);
                Err(e)
            }
        }
    }
}

/// Task that displays progress updates on the keyboard
pub async fn progress_task(
    keyboard: Arc<Mutex<Keyboard>>,
    mut progress_rx: watch::Receiver<ProgressState>,
    cancellation: Arc<GhostwriterCancellation>,
) -> Result<()> {
    info!("Progress task starting");

    let mut current_state = ProgressState::Idle;
    let cancel_token = cancellation.execution_token();

    loop {
        tokio::select! {
            // Check for cancellation
            _ = cancel_token.cancelled() => {
                info!("Progress task cancelled");
                // Clear any progress display
                if let Ok(mut kb) = keyboard.lock() {
                    let _ = kb.progress_end();
                }
                return Ok(());
            }

            // Watch for progress updates
            result = progress_rx.changed() => {
                if result.is_err() {
                    info!("Progress sender dropped, exiting progress task");
                    break;
                }

                let new_state = progress_rx.borrow().clone();
                if new_state != current_state {
                    current_state = new_state.clone();

                    match &current_state {
                        ProgressState::Idle => {
                            info!("Progress: Idle");
                            if let Ok(mut kb) = keyboard.lock() {
                                let _ = kb.progress_end();
                            }
                        }
                        ProgressState::WaitingForTrigger => {
                            info!("Progress: Waiting for trigger");
                        }
                        ProgressState::TakingScreenshot => {
                            info!("Progress: Taking screenshot...");
                        }
                        ProgressState::LlmState(ModelExecutionStatus::BuildingContext) => {
                            info!("Progress: Building context...");
                            if let Ok(mut kb) = keyboard.lock() {
                                let _ = kb.progress("Thinking");
                            }
                        }
                        ProgressState::LlmState(ModelExecutionStatus::LlmProcessing) => {
                            info!("Progress: Thinking...");
                        }
                        ProgressState::LlmState(ModelExecutionStatus::ProcessingResponse) => {
                            info!("Progress: Processing response...");
                        }
                        ProgressState::LlmState(ModelExecutionStatus::CallingTools) => {
                            info!("Progress: Executing tools...");
                            if let Ok(mut kb) = keyboard.lock() {
                                let _ = kb.progress_end();
                            }
                        }
                        ProgressState::LlmState(ModelExecutionStatus::Done) => {
                            debug!("Progress: LLM Done");
                        }
                        ProgressState::LlmState(ModelExecutionStatus::Error(msg)) => {
                            debug!("Progress: Error - {}", msg);
                        }
                        ProgressState::Done => {
                            debug!("Progress: Done");
                        }
                    }
                }
            }

            // Add dots for thinking state
            _ = sleep(Duration::from_millis(500)) => {
                if matches!(current_state, ProgressState::LlmState(ModelExecutionStatus::LlmProcessing)) {
                    // Not while the answer is being typed: waiting for the keyboard here
                    // would put the dot after the answer, where nothing erases it.
                    if let Ok(mut kb) = keyboard.try_lock() {
                        let _ = kb.progress(".");
                    }
                }
            }
        }
    }

    Ok(())
}

/// Typed to see which line the text cursor is on, and erased again once it has shown.
/// A space: all that shows is the cursor moving, and one that could not be erased is
/// not in the way.
const CURSOR_MARKER: &str = " ";

/// How often the screen is looked at for the marker, and how long is waited before
/// each look. The tablet can take a few tenths of a second to draw what was typed.
const MARKER_LOOKS: u32 = 6;
const MARKER_LOOK_PAUSE: Duration = Duration::from_millis(120);

/// The most blank lines put in front of an answer in one go
const MAX_ENTERS: u32 = 40;

/// The screen as it is now
fn screenshot_now(screenshot: &mut Screenshot) -> Result<Ink> {
    screenshot.take_screenshot()?;
    Ok(Ink::from_image(screenshot.pixels().context("the screenshot has no pixels")?))
}

/// What came of looking for the text cursor
enum CursorLine {
    /// The screen before the marker was typed, and where the marker then showed on it
    Found(Ink, Band),
    /// Nothing on the screen changed
    NotShown,
    /// The whole page changed: it was scrolled to bring the cursor into view
    PageMoved,
}

/// Find the line the text cursor is on, by typing a marker and watching the screen for it.
///
/// The marker is erased again only once it has been seen. Erasing one that never took,
/// because the tablet was not ready for typing yet, would take out what is in front of
/// the cursor instead.
async fn find_cursor_line(keyboard: &Arc<Mutex<Keyboard>>, screenshot: &mut Screenshot) -> Result<CursorLine> {
    let lock = || keyboard.lock().map_err(|_| anyhow::anyhow!("keyboard lock poisoned"));

    let before = screenshot_now(screenshot)?;
    lock()?.string_to_keypresses(CURSOR_MARKER)?;

    for _ in 0..MARKER_LOOKS {
        sleep(MARKER_LOOK_PAUSE).await;
        let Some(bands) = changed_bands(&before, &screenshot_now(screenshot)?) else {
            return Ok(CursorLine::PageMoved);
        };
        if let Some(&line) = bands.last() {
            lock()?.string_to_keypresses(&"\x08".repeat(CURSOR_MARKER.len()))?;
            sleep(MARKER_LOOK_PAUSE).await;
            return Ok(CursorLine::Found(before, line));
        }
    }
    Ok(CursorLine::NotShown)
}

/// Make sure the text cursor is below everything on the page that typed text would
/// otherwise run across: the handwritten question, a drawing, an earlier answer.
///
/// The cursor has just been asked for below the content with a tap. That does not
/// always get it there: the tablet ignores taps near the bottom of the screen, and
/// content can reach further down than a tap works. So the cursor's line is looked up
/// and Enter is pressed while there is still content at or below it.
async fn keep_text_cursor_clear_of_content(keyboard: &Arc<Mutex<Keyboard>>) -> Result<()> {
    let mut screenshot = Screenshot::new()?;

    for _ in 0..3 {
        let mut found = find_cursor_line(keyboard, &mut screenshot).await?;
        if matches!(found, CursorLine::PageMoved) {
            // The cursor is in view now, so the page will hold still: look again
            found = find_cursor_line(keyboard, &mut screenshot).await?;
        }
        let CursorLine::Found(page, line) = found else {
            info!("Text cursor not found on the screen, typing where it is");
            return Ok(());
        };

        let Some(content_bottom) = lowest_content_row(&page, line.top, Some(&line)) else {
            info!("Text cursor at row {} is clear of what is on the page", line.top);
            return Ok(());
        };
        let presses = enters_needed(&line, content_bottom).clamp(1, MAX_ENTERS);
        info!(
            "Content reaches row {}, text cursor is at row {}: pressing Enter {} times",
            content_bottom, line.top, presses
        );
        keyboard
            .lock()
            .map_err(|_| anyhow::anyhow!("keyboard lock poisoned"))?
            .string_to_keypresses(&"\n".repeat(presses as usize))?;
        sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

/// Task that processes a trigger: screenshot → LLM → tool execution
pub async fn processing_task(
    config: Config,
    engine: Arc<TokioMutex<Box<dyn LLMEngine>>>,
    progress_tx: watch::Sender<ProgressState>,
    cancellation: Arc<GhostwriterCancellation>,
    touch: Arc<tokio::sync::RwLock<Touch>>,
    keyboard: Arc<Mutex<Keyboard>>,
) -> Result<()> {
    info!("Processing task: starting");

    // From the screenshot to the last stroke, the tablet should not be slowing itself down
    let _full_speed = FullSpeed::hold();

    // Update progress: taking screenshot
    info!("Setting ProgressState::TakingScreenshot");
    let _ = progress_tx.send(ProgressState::TakingScreenshot);
    tokio::time::sleep(Duration::from_millis(10)).await; // Give progress_task time

    // Take screenshot
    let screenshot_path = config.save_screenshot.clone();
    // The page as the user left it, for working out where typed text can go
    let mut page = None;
    let base64_image = if let Some(input_png) = &config.input_png {
        BASE64_STANDARD.encode(std::fs::read(input_png)?)
    } else {
        let mut screenshot = if config.is_test_mode() {
            let simulation_config = SimulationConfig::from_config(&config);
            Screenshot::new_simulated(simulation_config)?
        } else {
            Screenshot::new()?
        };
        screenshot.take_screenshot()?;
        if let Some(save_screenshot) = &config.save_screenshot {
            info!("Saving screenshot to {}", save_screenshot);
            screenshot.save_image(save_screenshot)?;
        }
        page = screenshot.pixels().map(Ink::from_image);
        screenshot.base64()?
    };

    if config.no_submit {
        info!("Skipping LLM submission (no_submit mode)");
        let _ = progress_tx.send(ProgressState::Done);
        return Ok(());
    }

    // Tap the page to put the text cursor where the answer should start (before showing
    // "Thinking"). Typed text takes no notice of handwriting, so the tap goes just below
    // whatever is on the page; on an empty page, at the bottom, which puts the cursor at
    // the end of the text.
    let can_type = !(config.is_test_mode() || config.no_draw || config.no_keyboard);
    let page = page.filter(|_| can_type);
    let tap_row = page.as_ref().and_then(row_to_tap).map_or(1023, |row| row as i32);

    // The trigger task holds the shared touch lock while it waits for the next corner tap,
    // so on a real device tap through a separate handle instead of waiting for that lock.
    let tap_result = if config.is_test_mode() {
        touch.write().await.tap_row(tap_row).await
    } else {
        match Touch::new(config.no_draw, crate::touch::TriggerCorner::UpperRight) {
            Ok(mut own_touch) => own_touch.tap_row(tap_row).await,
            Err(e) => Err(e),
        }
    };
    if let Err(e) = tap_result {
        info!("Failed to tap the page: {}", e);
    }

    if page.is_some() {
        info!("Asked for the text cursor at row {}", tap_row);
        // Let the tablet place the cursor, and scroll if it has to
        sleep(Duration::from_millis(400)).await;
        if let Err(e) = keep_text_cursor_clear_of_content(&keyboard).await {
            info!("Could not check where the text cursor is: {}", e);
        }
    }

    // Update progress: building context
    let _ = progress_tx.send(ProgressState::LlmState(ModelExecutionStatus::BuildingContext));
    tokio::time::sleep(Duration::from_millis(10)).await; // Give progress_task time

    // Apply segmentation if requested
    let segmentation_description = if config.apply_segmentation {
        let image_path = config
            .input_png
            .as_ref()
            .or(screenshot_path.as_ref())
            .ok_or_else(|| anyhow::anyhow!("Segmentation requires either input_png or save_screenshot"))?;

        info!("Applying segmentation to {}", image_path);
        let analyzer = ImageAnalyzer::new(0.001, 10); // min_region_size=0.1%, max_regions=10
        match analyzer.analyze_image(image_path) {
            Ok(result) => {
                let description = analyzer.generate_description(&result);
                info!("Segmentation found {} regions", result.regions.len());
                Some(description)
            }
            Err(e) => {
                info!("Segmentation failed: {}, continuing without it", e);
                None
            }
        }
    } else {
        None
    };

    // Load prompt
    let mut prompt_general_raw = load_config(&config.prompt)?;
    if config.draws_in_colour() {
        prompt_general_raw = for_colour_display(&prompt_general_raw);
    }
    let prompt_general_json = serde_json::from_str::<serde_json::Value>(prompt_general_raw.as_str())?;
    let mut prompt = prompt_general_json["prompt"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Prompt file '{}' missing required 'prompt' field", config.prompt))?
        .to_string();

    // Add segmentation to prompt if available
    if let Some(seg_desc) = segmentation_description {
        prompt.push_str("\n\nImage Analysis:\n");
        prompt.push_str(&seg_desc);
    }

    // Prepare engine
    let mut engine_guard = engine.lock().await;
    engine_guard.clear_content();
    engine_guard.add_image_content(&base64_image);
    engine_guard.add_text_content(&prompt);

    // Create status callback that wraps model execution status in LlmState
    let progress_tx_clone = progress_tx.clone();
    let status_callback = Some(Box::new(move |status: ModelExecutionStatus| {
        let _ = progress_tx_clone.send(ProgressState::LlmState(status));
    }) as Box<dyn FnMut(ModelExecutionStatus) + Send>);

    // Execute LLM with proper error handling
    info!("Processing task: calling LLM");
    let execution_result = engine_guard.execute(&cancellation, status_callback).await;

    // Write model output if configured
    if let Some(model_output_file) = &config.model_output_file {
        info!("Would write model output to {}", model_output_file);
        // Note: The actual model output would need to be captured from the engine
        // This is a placeholder - the LLMEngine trait would need to expose the raw response
    }

    // Handle execution result
    match execution_result {
        Ok(_) => {
            let _ = progress_tx.send(ProgressState::Done);
            info!("Processing task: completed successfully");
            Ok(())
        }
        Err(e) => {
            let error_msg = e.to_string();
            info!("Processing task: LLM error: {}", error_msg);

            // Only send error state if not already cancelled
            if !error_msg.contains("cancelled") && !error_msg.contains("canceled") {
                let _ = progress_tx.send(ProgressState::LlmState(ModelExecutionStatus::Error(error_msg.clone())));
                // Keep error visible for a moment
                sleep(Duration::from_secs(2)).await;
            }

            // Return to idle state
            let _ = progress_tx.send(ProgressState::Idle);
            Err(e)
        }
    }
}
