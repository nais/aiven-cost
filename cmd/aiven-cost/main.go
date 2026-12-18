package main

import (
	"context"
	"fmt"
	"os"
	"time"

	"github.com/nais/aiven-cost/internal/aiven"
	"github.com/nais/aiven-cost/internal/bigquery"
	"github.com/nais/aiven-cost/internal/config"
	"github.com/nais/aiven-cost/internal/log"
	"github.com/sirupsen/logrus"
)

const (
	exitCodeOK = iota
	exitCodeConfigError
	exitCodeLoggerError
	exitCodeRunError
)

func main() {
	cfg, err := config.New()
	if err != nil {
		fmt.Println("failed to create config")
		os.Exit(exitCodeConfigError)
	}

	logger, err := log.New(cfg.Log.Format, cfg.Log.Level)
	if err != nil {
		fmt.Println("unable to create logger")
		os.Exit(exitCodeLoggerError)
	}

	err = run(cfg, logger)
	if err != nil {
		logger.WithError(err).Errorf("error in run()")
		os.Exit(exitCodeRunError)
	}

	os.Exit(exitCodeOK)
}

func run(cfg *config.Config, logger *logrus.Logger) error {
	ctx := context.Background()

	aivenClient, err := aiven.New(cfg.Aiven.ApiHost, cfg.Aiven.Token, cfg.Aiven.OrgID, cfg.Aiven.BillingGroupID, logger)
	if err != nil {
		return fmt.Errorf("failed to create client: %w", err)
	}

	bqClient, err := bigquery.New(ctx, cfg.BigQuery.ProjectID, cfg.BigQuery.Dataset, cfg.BigQuery.CostItemsTable, cfg.BigQuery.CurrencyTable)
	if err != nil {
		return fmt.Errorf("failed to create bigquery client: %w", err)
	}

	logger.Infof("create bigquery table if not exists")
	err = bqClient.CreateTableIfNotExists(ctx, bigquery.Line{}, cfg.BigQuery.CostItemsTable)
	if err != nil {
		return fmt.Errorf("failed to create cost table: %w", err)
	}

	logger.Infof("delete unpaid cost lines from bigquery")
	err = bqClient.DeleteUnpaid(ctx)
	if err != nil {
		return fmt.Errorf("failed to delete unpaid cost lines: %w", err)
	}

	logger.Infof("fetch cost item id and status from bigquery")
	bqInvoices, err := bqClient.FetchCostItemIDAndStatus(ctx)
	if err != nil {
		return fmt.Errorf("failed to fetch cost item id and status: %w", err)
	}

	logger.Infof("fetch service teams from bigquery")
	bqTeams, err := bqClient.FetchServiceTeams(ctx)
	if err != nil {
		return fmt.Errorf("failed to fetch service teams: %w", err)
	}

	logger.Infof("fetch latest paid date from bigquery")
	latestPaidDate, err := bqClient.FetchLatestPaidDate(ctx)
	if err != nil {
		return fmt.Errorf("failed to fetch latest paid date: %w", err)
	}
	logger.Infof("latest paid date: %s", latestPaidDate)

	logger.Infof("fetch aiven invoices")
	parsed, err := time.Parse("2006-01", latestPaidDate)
	if err != nil {
		return fmt.Errorf("invalid latestPaidDate format %q: %w", latestPaidDate, err)
	}
	now := time.Now().UTC()
	startingDate := parsed.AddDate(0, 1, 0).Format("2006-01-02")
	endingDate := time.Date(now.Year(), now.Month()+1, 0, 0, 0, 0, 0, time.UTC).Format("2006-01-02")
	logger.Infof("fetching invoices from %s to %s", startingDate, endingDate)
	aivenInvoices, err := aivenClient.GetInvoices(ctx, startingDate, endingDate)
	if err != nil {
		return fmt.Errorf("failed to get invoices: %w", err)
	}

	logger.Infof("filter out paid invoices")
	unprocessedInvoices := filterPaidInvoices(aivenInvoices, bqInvoices)
	logger.Infof("fetch invoice details from aiven and insert into bigquery for %d invoices of a total of %d", len(unprocessedInvoices), len(aivenInvoices))
	for _, invoice := range unprocessedInvoices {
		invoiceLines, err := aivenClient.GetInvoiceLines(ctx, invoice, bqTeams)
		if err != nil {
			return fmt.Errorf("failed to get invoice details for invoice %s: %w", invoice.InvoiceId, err)
		}

		err = bqClient.InsertCostItems(ctx, invoiceLines)
		if err != nil {
			return fmt.Errorf("failed to insert cost item into bigquery: %w", err)
		}
	}

	logger.Info("aiven-cost completed successfully")

	return nil
}

func filterPaidInvoices(aivenInvoices []aiven.Invoice, bqInvoices map[string]string) []aiven.Invoice {
	unprocessedInvoices := make([]aiven.Invoice, 0)
	for _, invoice := range aivenInvoices {
		if _, ok := bqInvoices[invoice.InvoiceId]; ok && bqInvoices[invoice.InvoiceId] == "paid" {
			continue
		}
		unprocessedInvoices = append(unprocessedInvoices, invoice)
	}
	return unprocessedInvoices
}
