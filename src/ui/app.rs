                            continue;
                        }
                        let preview = Arc::clone(&preview_window);
                        let frame_runner = Arc::clone(&runner);
                        let previous_cursor = previous_cursor_center;
                        let result = cx.background_executor().spawn(async move {
                            let path = {
                                let slot = preview.lock().map_err(|_| anyhow::anyhow!("截图阶段：预览窗口状态不可用"))?;
                                let window = slot.as_ref().ok_or_else(|| anyhow::anyhow!("截图阶段：预览窗口尚未准备好"))?;
                                anyhow::Context::context(window.capture_for_ocr(), "截图阶段")?.0
                            };
                            // Detect the visible iOS pointer from the same source screenshot
                            // before TaskRunner removes the temporary capture file.
                            let cursor_detection = crate::automation::detect_cursor_in_file_near(
                                &path,
                                previous_cursor,
                            ).ok().flatten();
                            let update = frame_runner
                                .lock()
                                .map_err(|_| anyhow::anyhow!("任务执行器状态不可用"))?
                                .process_capture(
                                path,
                                save_failed_screenshots,
                                |image_path| {
                                    rust_phone_control::ocr::recognize_path_cached_with_boxes(image_path)
                                        .map(|(backend, text, performance, boxes)| {
                                            (backend, text, performance.inference_ms, boxes)
                                        })
                                },
                            )
                            .map_err(|error| anyhow::anyhow!("OCR阶段：{error}"))?;
                            Ok::<_, anyhow::Error>((update, cursor_detection))
                        }).await;
                        match result {
                            Ok((update, cursor_detection)) => {
                                if let Some(cursor) = cursor_detection {