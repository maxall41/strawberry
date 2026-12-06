use std::sync::Arc;

use anyhow::{Result, anyhow, ensure};
use image::RgbaImage;

use crate::{
    EncodedImage, GpuImageProcessor, ImageOperation, TrackedEncoder,
    float_filters::{FilterChannel, GpuFloatFilters, PLANE_BYTES_PER_PIXEL},
};

pub struct GpuDifferenceOfGaussians {
    filters: GpuFloatFilters,
}

/// The standard deviations of the Gaussians whose difference is taken.
pub struct DogSigmas {
    small: f32,
    large: f32,
}

impl GpuDifferenceOfGaussians {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        Ok(Self {
            filters: GpuFloatFilters::new(gpu).await?,
        })
    }

    /// Apply small Gaussian minus large Gaussian to internal BGRA luminance.
    /// Negative responses are clipped to black for the unsigned image pipeline.
    ///
    /// # Errors
    /// Returns an error for invalid sigmas, empty images, invalid tiles, or GPU failures.
    pub async fn apply(
        &self,
        image: &RgbaImage,
        small_sigma: f32,
        large_sigma: f32,
    ) -> Result<RgbaImage> {
        ensure!(
            small_sigma.is_finite()
                && large_sigma.is_finite()
                && small_sigma >= 0.1
                && small_sigma < large_sigma
                && large_sigma <= 64.0,
            "DoG requires 0.1 <= small sigma < large sigma <= 64"
        );
        ensure!(image.width() > 0 && image.height() > 0, "Empty DoG image");
        let sigmas = DogSigmas {
            small: small_sigma,
            large: large_sigma,
        };
        self.process_image(&sigmas, image).await
    }
}

impl ImageOperation for GpuDifferenceOfGaussians {
    type Params = DogSigmas;
    const BYTES_PER_PIXEL: u64 = PLANE_BYTES_PER_PIXEL;

    /// Return the processor that compiled the filters.
    fn get_gpu(&self) -> &GpuImageProcessor {
        self.filters.get_gpu()
    }

    /// Return the larger Gaussian's kernel radius, the farthest a response samples.
    fn get_reach(&self, sigmas: &DogSigmas) -> Result<usize> {
        num_traits::cast((sigmas.large * 3.0).ceil())
            .ok_or_else(|| anyhow!("DoG sigma {} is out of range", sigmas.large))
    }

    /// Record the luminance response and its packing into gray pixels, keeping source alpha.
    async fn encode_image<'a>(
        &'a self,
        sigmas: &DogSigmas,
        encoder: &mut TrackedEncoder<'a>,
        image: &RgbaImage,
    ) -> Result<EncodedImage<'a>> {
        let (width, height) = image.dimensions();
        let mut batch = self.filters.begin_batch(encoder, width, height)?;
        let pixels = batch.upload_pixels(image).await?;
        let luminance = batch
            .extract_channel(&pixels, FilterChannel::Luminance)
            .await?;
        let small = batch.blur_gaussian(&luminance, sigmas.small).await?;
        let large = batch.blur_gaussian(&luminance, sigmas.large).await?;
        let response = batch.subtract(&small, &large).await?;
        // Equal color channels work in both BGRA and RGBA.
        let output = batch.pack_gray_pixels(&response, &pixels).await?;
        Ok(EncodedImage::new(output, width, height, vec![pixels.0]))
    }
}
