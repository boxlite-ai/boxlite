package controllers

import (
	"errors"
	"net/http"

	runnerboxlite "github.com/boxlite-ai/runner/pkg/boxlite"
	"github.com/boxlite-ai/runner/pkg/runner"
	"github.com/gin-gonic/gin"
)

func BoxliteMetrics(ctx *gin.Context) {
	r, err := runner.GetInstance(nil)
	if err != nil {
		ctx.JSON(http.StatusInternalServerError, gin.H{"error": err.Error()})
		return
	}

	boxId := ctx.Param("boxId")

	metrics, err := r.Boxlite.BoxMetrics(ctx.Request.Context(), boxId)
	if err != nil {
		respondMetricsError(ctx, err)
		return
	}

	ctx.JSON(http.StatusOK, metrics.RunnerResponse())
}

func respondMetricsError(ctx *gin.Context, err error) {
	if errors.Is(err, runnerboxlite.ErrBoxNotRunning) {
		respondError(ctx, http.StatusConflict, err.Error(), "InvalidStateError", "invalid_state")
		return
	}
	class, message := copyErrorDetails(err)
	respondError(ctx, class.status, message, class.errorType, class.code)
}
